//! The player surface as a view: pure functions of the app state.

use super::*;
use crate::ui::{
    format_duration, format_specs, format_track_num, idiom_tone, mono_span, truncate_middle,
};
use tern_sdk::ui::{
    self, BadgeSpec, Bound, ButtonSize, Column, Extent, Node, StatItem, TableRow, TextAlign,
    TextCell, Tone, View,
};
use tern_sdk::{nodes, spans};

impl PlayerApp {
    pub fn view(&self, now_ms: u64, plain: bool) -> View<PlayerMsg> {
        let mut main_children: Vec<Node<PlayerMsg>> = vec![
            self.head_row().into(),
            self.stats_strip(now_ms).into(),
            self.nav_tabs().into(),
        ];
        if self.tab != PlayerTab::Queue {
            main_children.push(self.search_toolbar().into());
        }
        main_children.push(match &self.library.phase {
            Phase::Loading => ui::skeleton().key("body").shape("rows").rows(12_u32).into(),
            Phase::Failed(reason) => self.library_error_card(reason).into(),
            Phase::Ready => self.body(plain),
        });

        let mut dock_children: Vec<Node<PlayerMsg>> = Vec::new();
        if self.confirm_clear {
            dock_children.push(self.confirm_clear_card().into());
        }
        if let Connection::Offline(reason) = &self.connection {
            dock_children.push(self.offline_card(reason).into());
        }
        dock_children.push(self.transport_dock(now_ms).into());
        if let Some(legend) = self.legend() {
            dock_children.push(legend.into());
        }

        let mut view = View::new()
            .main(ui::col().gap("md").children(main_children))
            .dock(ui::col().gap("sm").children(dock_children));
        if let Some(toast) = &self.toast {
            let node = ui::toast(toast.text.clone()).key(format!("toast{}", toast.seq));
            let node = match toast.kind {
                ToastKind::Done => node,
                ToastKind::Error => node.tone(Tone::Error),
            };
            view = view.layer(ui::col().child(node));
        }
        view
    }

    fn head_row(&self) -> ui::Row<PlayerMsg> {
        let (state_label, state_tone) = match &self.connection {
            Connection::Connecting => ("Connecting…", Tone::Muted),
            Connection::Offline(_) => ("Offline", Tone::Error),
            Connection::Live => match self.snapshot.state {
                PlaybackStatusKind::Playing => ("Playing", Tone::Accent),
                PlaybackStatusKind::Paused => ("Paused", Tone::Neutral),
                PlaybackStatusKind::Stopped => ("Stopped", Tone::Muted),
            },
        };
        let meta = format!(
            "{} · {}",
            plural(self.library.releases.len(), "release", "releases"),
            plural(self.library.tracks.len(), "track", "tracks")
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
                            .icon("revert")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .busy(self.refreshing)
                            .title("Refresh (⇧R)")
                            .on_click(PlayerMsg::Refresh),
                    )
                    .child(
                        ui::button("Quit")
                            .key("quit")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Quit (Q) — playback continues")
                            .on_click(PlayerMsg::Quit),
                    ),
            )
    }

    fn stats_strip(&self, now_ms: u64) -> ui::Stats<PlayerMsg> {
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

        let pos_ms = self.position_ms(now_ms);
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
            .tab(
                "releases",
                spans!["Releases ", count(self.library.releases.len())],
            )
            .tab(
                "tracks",
                spans!["Tracks ", count(self.library.tracks.len())],
            )
            .tab("queue", spans!["Queue ", count(self.queue.len())])
            .on_select(|id| PlayerTab::from_id(id).map_or(PlayerMsg::Noop, PlayerMsg::Tab))
    }

    fn search_toolbar(&self) -> ui::Row<PlayerMsg> {
        let mut input = ui::input()
            .key("search")
            .icon("search")
            .text(self.filter.draft())
            .cursor(self.filter.cursor_utf16())
            .placeholder("Filter library, e.g. composer:bach year:1990s")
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
            .child(input.grow(1.0).basis(0.0));
        let field = match self.filter.error() {
            Some(error) => field.error(error),
            None => field,
        };
        ui::row()
            .key("toolbar")
            .align("start")
            .gap("md")
            .child(field)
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

    fn playing_dot(&self) -> Tone {
        match self.snapshot.state {
            PlaybackStatusKind::Playing => Tone::Accent,
            PlaybackStatusKind::Paused => Tone::Neutral,
            PlaybackStatusKind::Stopped => Tone::Muted,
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
            .on_select(|id| match Target::from_row_id(id) {
                Some(Target::Release(id)) => PlayerMsg::SelectRelease(id),
                _ => PlayerMsg::Noop,
            })
            .on_activate(|id| match Target::from_row_id(id) {
                Some(target) => PlayerMsg::Act(Act::Play, target),
                None => PlayerMsg::Noop,
            });

        if let Some(id) = self.library.sel_release {
            table = table.selected(format!("r{id}"));
        }

        let playing_release_id = self.snapshot.current.as_ref().map(|c| c.release_id);
        for rel in &self.library.releases {
            let mut title_cell = TextCell::new(rel.title.clone());
            if playing_release_id == Some(rel.id) {
                title_cell = title_cell.dot(self.playing_dot());
            }
            let year = rel.year.map(|y| y.to_string()).unwrap_or_default();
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
            .on_select(|id| match Target::from_row_id(id) {
                Some(Target::Track(id)) => PlayerMsg::SelectTrack(id),
                _ => PlayerMsg::Noop,
            })
            .on_activate(|id| match Target::from_row_id(id) {
                Some(target) => PlayerMsg::Act(Act::Play, target),
                None => PlayerMsg::Noop,
            });

        if let Some(id) = self.library.sel_track {
            table = table.selected(format!("t{id}"));
        }

        let playing_track_id = self.snapshot.current.as_ref().map(|c| c.track_id);
        for tr in &self.library.tracks {
            let mut title_cell = TextCell::new(tr.title.clone());
            if playing_track_id == Some(tr.id) {
                title_cell = title_cell.dot(self.playing_dot());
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
            .empty("Nothing queued. Press Enter on a release or track to play it.")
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
            .on_select(|id| match QueueKey::from_row_id(id) {
                Some(key) => PlayerMsg::SelectQueue(key),
                None => PlayerMsg::Noop,
            })
            .on_activate(|id| match QueueKey::from_row_id(id) {
                Some(key) => PlayerMsg::Act(Act::Play, Target::Queue(key)),
                None => PlayerMsg::Noop,
            });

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
            let mut title_cell = TextCell::new(entry.title.clone());
            if self.snapshot.cursor == Some(idx) {
                title_cell = title_cell.dot(self.playing_dot());
            }
            table = table.row(
                TableRow::new(key.row_id())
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
        let rel = self.library.release_detail.as_ref()?;
        let year = rel.year.map(|y| y.to_string());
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
                ui::text(ui::span(format!("… and {} more", rel.tracks.len() - 8)).style("muted"))
                    .key("tr_more"),
            );
        }

        let target = Target::Release(rel.id);
        let meta = match year {
            Some(y) => format!("{} · {y}", rel.album_artist),
            None => rel.album_artist.clone(),
        };
        Some(
            ui::card()
                .head(rel.title.clone())
                .meta(meta)
                .end(self.play_button(target))
                .child(kv.key("kv"))
                .child(ui::col().key("tracklist").gap("none").children(track_lines))
                .child(self.placement_buttons(target)),
        )
    }

    fn selected_track_card(&self) -> Option<ui::Card<PlayerMsg>> {
        let tr = self.library.track_detail.as_ref()?;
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
            .filter(|c| {
                !matches!(
                    c.role,
                    crate::model::CreditRole::Artist | crate::model::CreditRole::AlbumArtist
                )
            })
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

        let target = Target::Track(tr.id);
        Some(
            ui::card()
                .head(tr.title.clone())
                .meta(format!("{} · {}", tr.artist, tr.album))
                .end(self.play_button(target))
                .child(kv.key("kv"))
                .child(self.placement_buttons(target)),
        )
    }

    fn selected_queue_card(&self) -> Option<ui::Card<PlayerMsg>> {
        let key = self.queue_sel?;
        let idx = key.index_in(&self.queue)?;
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

        let target = Target::Queue(key);
        let actions = ui::row()
            .key("actions")
            .gap("xs")
            .child(
                ui::button("Move up")
                    .key("up")
                    .size(ButtonSize::Sm)
                    .disabled(idx == 0)
                    .title("Move up (⇧K)")
                    .on_click(PlayerMsg::Act(Act::MoveUp, target)),
            )
            .child(
                ui::button("Move down")
                    .key("down")
                    .size(ButtonSize::Sm)
                    .disabled(idx + 1 >= self.queue.len())
                    .title("Move down (⇧J)")
                    .on_click(PlayerMsg::Act(Act::MoveDown, target)),
            )
            .child(
                ui::button("Play next")
                    .key("next")
                    .size(ButtonSize::Sm)
                    .title("Play next (⇧N)")
                    .on_click(PlayerMsg::Act(Act::PlayNext, target)),
            )
            .child(
                ui::button("Remove")
                    .key("remove")
                    .size(ButtonSize::Sm)
                    .title("Remove (D)")
                    .on_click(PlayerMsg::Act(Act::Remove, target)),
            );

        Some(
            ui::card()
                .head(entry.title.clone())
                .meta(format!("{} · {}", entry.artist, entry.album))
                .end(self.play_button(target))
                .child(kv.key("kv"))
                .child(actions),
        )
    }

    /// The card's primary action. It carries the Enter keycap only while Enter does it.
    fn play_button(&self, target: Target) -> ui::Button<PlayerMsg> {
        let (label, icon) = match target {
            Target::Queue(_) => ("Jump", "play"),
            _ => ("Play", "play"),
        };
        let button = ui::button(label)
            .key("play")
            .icon(icon)
            .variant("primary")
            .size(ButtonSize::Sm)
            .on_click(PlayerMsg::Act(Act::Play, target));
        if self.enter_is_free() {
            button.keys(["enter"])
        } else {
            button
        }
    }

    fn placement_buttons(&self, target: Target) -> ui::Row<PlayerMsg> {
        ui::row()
            .key("actions")
            .gap("xs")
            .child(
                ui::button("Play next")
                    .key("next")
                    .size(ButtonSize::Sm)
                    .title("Play next (⇧N)")
                    .on_click(PlayerMsg::Act(Act::PlayNext, target)),
            )
            .child(
                ui::button("Append")
                    .key("append")
                    .size(ButtonSize::Sm)
                    .title("Append (A)")
                    .on_click(PlayerMsg::Act(Act::Append, target)),
            )
    }

    /// Whether Enter acts on the selection (not while a strip or the filter field has it).
    fn enter_is_free(&self) -> bool {
        !self.confirm_clear && !self.filter.is_editing()
    }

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
                    .size(ButtonSize::Md)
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
                    .size(ButtonSize::Md)
                    .busy(self.refreshing)
                    .title("Retry (⇧R)")
                    .on_click(PlayerMsg::Refresh),
            )
            .child(ui::code(reason.to_string()).key("reason"))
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
                    .on_click(PlayerMsg::CancelClear),
            )
            .child(
                ui::button("Clear queue")
                    .key("go")
                    .variant("danger")
                    .size(ButtonSize::Md)
                    .keys(["enter"])
                    .on_click(PlayerMsg::ConfirmClear),
            );
        ui::card()
            .key("confirm_clear")
            .tone(Tone::Error)
            .head(format!(
                "Clear {} from the queue?",
                plural(self.queue.len(), "track", "tracks")
            ))
            .end(buttons)
            .child(ui::text("Playback stops and the queue is emptied.").key("body"))
    }

    fn transport_dock(&self, now_ms: u64) -> ui::Col<PlayerMsg> {
        let pos_ms = self.position_ms(now_ms);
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
            None => (0.0, "Nothing playing".to_string()),
        };

        let is_playing = self.snapshot.state == PlaybackStatusKind::Playing;
        let mut toggle = ui::button(if is_playing { "Pause" } else { "Play" })
            .key("toggle")
            .icon(if is_playing { "pause" } else { "play" })
            .size(ButtonSize::Md)
            .on_click(PlayerMsg::TogglePause);
        if self.enter_is_free() {
            toggle = toggle.keys(["space"]);
        }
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
                            .title("Previous (B)")
                            .on_click(PlayerMsg::Prev),
                    )
                    .child(toggle)
                    .child(
                        ui::button("Next")
                            .key("next")
                            .icon("frame-next")
                            .size(ButtonSize::Md)
                            .title("Next (N)")
                            .on_click(PlayerMsg::Next),
                    )
                    .child(
                        ui::button("Stop")
                            .key("stop")
                            .icon("stop")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Stop (X)")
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
                            .title("Back 10 seconds (←)")
                            .on_click(PlayerMsg::Seek(Seek::By(-10_000))),
                    )
                    .child(
                        ui::button("+10s")
                            .key("seek_fwd")
                            .icon("fast-forward")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Forward 10 seconds (→)")
                            .on_click(PlayerMsg::Seek(Seek::By(10_000))),
                    )
                    .child(
                        ui::button("Shuffle")
                            .key("shuffle")
                            .icon("swap")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Shuffle (S)")
                            .on_click(PlayerMsg::Shuffle),
                    )
                    .child(
                        ui::button(format!("Repeat: {}", self.snapshot.repeat))
                            .key("repeat")
                            .icon("repeat")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Repeat (R)")
                            .on_click(PlayerMsg::CycleRepeat),
                    )
                    .child(
                        ui::button("−")
                            .key("vol_down")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Volume down (-)")
                            .on_click(PlayerMsg::Volume(Volume::By(-0.05))),
                    )
                    .child(
                        ui::button("+")
                            .key("vol_up")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title("Volume up (+)")
                            .on_click(PlayerMsg::Volume(Volume::By(0.05))),
                    ),
            );

        ui::col()
            .key("transport")
            .gap("xs")
            .child(ui::progress().key("progress").value(frac).label(label))
            .child(controls)
    }

    /// The page's keys that have no button, on one short line; none below the narrow breakpoint
    /// or while a strip holds the keys.
    fn legend(&self) -> Option<ui::TextNode<PlayerMsg>> {
        if self.narrow() || self.confirm_clear {
            return None;
        }
        let keys: &[(&str, &str)] = if self.filter.is_editing() {
            &[("⏎", "apply"), ("esc", "cancel")]
        } else if self.tab == PlayerTab::Queue {
            &[("↑↓", "move"), ("⇥", "views")]
        } else {
            &[("↑↓", "move"), ("⇥", "views"), ("/", "filter")]
        };
        let mut line = Vec::new();
        for (i, (key, what)) in keys.iter().enumerate() {
            if i > 0 {
                line.push(ui::span("  ·  ").style("muted"));
            }
            line.push(ui::span(*key).style("key"));
            line.push(ui::span(format!(" {what}")).style("muted"));
        }
        Some(ui::text(line).key("keys"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Idiom, Provenance, ProvenanceSource, ReleaseDetail, ReleaseRow, TrackDetail, TrackRow,
    };
    use std::collections::BTreeMap;
    use tern_sdk::reconcile::{Doc, Tree};

    pub(crate) fn entry(track_id: i64, title: &str) -> QueueEntry {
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

    pub(crate) fn detail(id: i64, title: &str) -> TrackDetail {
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
    pub(crate) fn sample_app() -> PlayerApp {
        let mut app = PlayerApp::new("idiom:score", PlayerTab::Releases);
        app.connection = Connection::Live;
        app.library.phase = Phase::Ready;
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

    fn find<'a>(tree: &'a Tree, id: &str) -> Option<&'a Tree> {
        if tree.id() == id {
            return Some(tree);
        }
        tree.children().iter().find_map(|c| find(c, id))
    }

    fn reconciles(app: &PlayerApp, plain: bool) -> Doc {
        Doc::from_view(app.view(105_000, plain)).expect("view reconciles")
    }

    #[test]
    fn every_tab_and_state_reconciles_and_the_plain_text_names_what_plays() {
        let mut app = sample_app();
        for tab in PlayerTab::ALL {
            app.tab = tab;
            reconciles(&app, false);
            let text = app.view(105_000, true).plain(100);
            assert!(text.contains("Terratus"), "{tab:?}: {text}");
        }

        app.confirm_clear = true;
        reconciles(&app, false);
        app.confirm_clear = false;

        app.connection = Connection::Offline("no daemon".to_string());
        reconciles(&app, false);
        assert!(app.view(105_000, true).plain(100).contains("Offline"));

        app.library.phase = Phase::Loading;
        reconciles(&app, false);
        app.library.phase = Phase::Failed("disk I/O error".to_string());
        assert!(
            app.view(105_000, true)
                .plain(100)
                .contains("disk I/O error")
        );

        app.library.phase = Phase::Ready;
        app.tab = PlayerTab::Releases;
        app.filter.focus();
        app.filter.edit(FilterEdit::Insert("year:soon".to_string()));
        app.filter.edit(FilterEdit::Apply);
        reconciles(&app, false);
    }

    #[test]
    fn the_filter_input_is_where_focus_is_sent() {
        let app = sample_app();
        let doc = reconciles(&app, false);
        let main = doc.regions()[0].as_ref().unwrap();
        let input = find(main, SEARCH_INPUT_ID).expect("the search input has the focus id");
        assert_eq!(input.kind(), "input");
    }

    #[test]
    fn a_toast_is_a_new_node_each_time() {
        let mut app = sample_app();
        app.toast_done("Playing Tyranny · 2 tracks");
        let first = reconciles(&app, false).regions()[2]
            .as_ref()
            .unwrap()
            .id()
            .to_owned();
        assert_eq!(first, "layer");
        let layer = |app: &PlayerApp| {
            let doc = reconciles(app, false);
            let layer = doc.regions()[2].clone().unwrap();
            layer
                .children()
                .iter()
                .map(|c| c.id().to_owned())
                .collect::<Vec<_>>()
        };
        let a = layer(&app);
        app.toast_done("Playing Tyranny · 2 tracks");
        let b = layer(&app);
        assert_ne!(a, b, "the same text shows again under a new key");
    }
}
