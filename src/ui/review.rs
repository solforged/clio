use crate::config::Config;
use crate::daemon::{DaemonRequest, SpawnContext, send_request};
use crate::import::{
    ReviewItemPayload, ReviewSummary, add_review_mbid_candidate, apply_review_as_is,
    apply_review_candidate, load_review_payload, skip_review_item,
};
use crate::ops::AttrEdit;
use crate::provider::CachedHttpClient;
use crate::store::{ReviewRow, Store};
use crate::ui::{confidence_tone, format_duration, mono_span, truncate_middle};
use std::collections::HashMap;
use std::path::Path;
use tern_sdk::ui::{
    self, BadgeSpec, Bound, ButtonSize, Column, Extent, Node, TableRow, TextAlign, TextCell, Tone,
    View,
};
use tern_sdk::{Font, Input, Options, Session, SurfaceOptions, spans};

const PROMPT_INPUT_ID: &str = "dock.prompt_card.prompt_input";

#[derive(Clone, Debug)]
pub enum ReviewMsg {
    SelectCandidate(usize),
    ApplySelected,
    ApplyAsIs,
    Preview,
    OpenMbidPrompt,
    OpenAttrPrompt,
    KeepNext,
    Skip,
    Quit,
    PromptSubmit,
    PromptCancel,
    PromptClear,
    FocusPrompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptKind {
    Mbid,
    Attr,
}

#[derive(Clone, Debug)]
struct PromptState {
    kind: PromptKind,
    text: String,
    cursor: usize,
}

impl PromptState {
    fn new(kind: PromptKind) -> Self {
        Self {
            kind,
            text: String::new(),
            cursor: 0,
        }
    }

    fn byte_offset(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }

    fn utf16_cursor(&self) -> usize {
        self.text
            .chars()
            .take(self.cursor)
            .map(char::len_utf16)
            .sum()
    }

    fn insert(&mut self, s: &str) {
        let cleaned = s.replace(['\r', '\n'], "");
        if cleaned.is_empty() {
            return;
        }
        let at = self.byte_offset(self.cursor);
        self.text.insert_str(at, &cleaned);
        self.cursor += cleaned.chars().count();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.byte_offset(self.cursor - 1);
        self.text.remove(at);
        self.cursor -= 1;
    }

    fn delete(&mut self) {
        if self.cursor >= self.text.chars().count() {
            return;
        }
        let at = self.byte_offset(self.cursor);
        self.text.remove(at);
    }
}

pub struct ReviewScreen {
    pub index: usize,
    pub total: usize,
    pub row: ReviewRow,
    pub payload: ReviewItemPayload,
    pub selected_candidate: usize,
    pub session_attrs: Vec<(String, String)>,
    prompt: Option<PromptState>,
    pub note: String,
    pub note_error: bool,
    pub previewing: bool,
}

impl ReviewScreen {
    pub fn new(
        index: usize,
        total: usize,
        row: ReviewRow,
        payload: ReviewItemPayload,
        base_attrs: &[(String, String)],
    ) -> Self {
        Self {
            index,
            total,
            row,
            payload,
            selected_candidate: 0,
            session_attrs: base_attrs.to_vec(),
            prompt: None,
            note: String::new(),
            note_error: false,
            previewing: false,
        }
    }

    fn set_note(&mut self, msg: impl Into<String>, error: bool) {
        self.note = msg.into();
        self.note_error = error;
    }

    fn move_candidate(&mut self, delta: isize) {
        let len = self.payload.candidates.len();
        if len == 0 {
            self.selected_candidate = 0;
            return;
        }
        let next = (self.selected_candidate as isize + delta).clamp(0, (len - 1) as isize);
        self.selected_candidate = next as usize;
    }

    pub fn view(&self, plain: bool) -> View<ReviewMsg> {
        let mut main_children: Vec<Node<ReviewMsg>> =
            vec![self.head_row().into(), self.body(plain)];
        if let Some(track_table) = self.pairing_table() {
            main_children.push(
                ui::rule()
                    .key("pair_rule")
                    .label("Track pairing for selected candidate")
                    .into(),
            );
            main_children.push(track_table.into());
        } else {
            main_children.push(ui::rule().key("inc_rule").label("Incoming tracks").into());
            main_children.push(self.incoming_only_table().into());
        }

        let mut dock_children: Vec<Node<ReviewMsg>> = Vec::new();
        if let Some(prompt) = &self.prompt {
            dock_children.push(self.prompt_strip(prompt).into());
        }
        dock_children.push(self.legend().into());

        View::new()
            .main(ui::col().gap("md").children(main_children))
            .dock(ui::col().gap("sm").children(dock_children))
    }

    fn head_row(&self) -> ui::Row<ReviewMsg> {
        let progress = format!(
            "Item {} of {} · #{} · {}",
            self.index + 1,
            self.total,
            self.row.id,
            truncate_middle(&self.row.source_dir, 56)
        );
        ui::row()
            .key("head")
            .justify("between")
            .align("center")
            .child(
                ui::row()
                    .key("title_group")
                    .align("baseline")
                    .gap("md")
                    .child(ui::text(ui::span("Clio Review").style("title")).key("title"))
                    .child(
                        ui::text(ui::span(progress).style("muted"))
                            .key("meta")
                            .title(self.row.source_dir.clone()),
                    ),
            )
            .child(
                ui::row()
                    .key("head_end")
                    .align("center")
                    .gap("sm")
                    .child(
                        ui::badge(self.row.reason.clone())
                            .key("reason")
                            .tone(Tone::Pending),
                    )
                    .child(
                        ui::button("Quit")
                            .key("quit")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["q"])
                            .on_click(ReviewMsg::Quit),
                    ),
            )
    }

    fn body(&self, plain: bool) -> Node<ReviewMsg> {
        let list_col = ui::col()
            .key("left")
            .gap("sm")
            .grow(1.0)
            .basis(0.0)
            .child(self.candidates_table());

        let detail = self
            .detail_card()
            .key("detail")
            .min(Bound::w(Extent::Ch(44.0)))
            .max(Bound::w(Extent::Ch(56.0)));

        if plain {
            ui::col()
                .key("body")
                .gap("md")
                .child(list_col)
                .child(detail)
                .into()
        } else {
            ui::row()
                .key("body")
                .align("stretch")
                .gap("lg")
                .child(list_col)
                .child(detail)
                .into()
        }
    }

    fn candidates_table(&self) -> ui::Table<ReviewMsg> {
        let mut table = ui::table()
            .key("candidates")
            .selectable(true)
            .empty("No online candidates — use MBID (`m`), As-Is (`u`), or Skip (`x`).")
            .col(
                Column::new("idx", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(
                Column::new("release", "Candidate Release")
                    .grow(1.0)
                    .priority(6.0),
            )
            .col(Column::new("artist", "Artist").priority(5.0))
            .col(
                Column::new("year", "Year")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(2.0),
            )
            .col(Column::new("score", "Match").priority(5.0))
            .on_select(|id| {
                let idx = id
                    .strip_prefix('c')
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                ReviewMsg::SelectCandidate(idx)
            })
            .on_activate(|_| ReviewMsg::ApplySelected);

        if !self.payload.candidates.is_empty() {
            table = table.selected(format!("c{}", self.selected_candidate));
        }

        for (idx, cand) in self.payload.candidates.iter().enumerate() {
            let tone = confidence_tone(cand.score);
            let year = cand
                .release
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "----".to_string());
            table = table.row(
                TableRow::new(format!("c{idx}"))
                    .cell("idx", format!("{}", idx + 1))
                    .cell(
                        "release",
                        TextCell::new(cand.release.title.clone()).dot(tone.clone()),
                    )
                    .cell("artist", cand.release.album_artist.clone())
                    .cell("year", year)
                    .cell("tracks", cand.release.tracks.len().to_string())
                    .cell(
                        "score",
                        BadgeSpec::new(format!("{:.0}%", cand.score * 100.0)).tone(tone),
                    ),
            );
        }
        table
    }

    fn detail_card(&self) -> ui::Card<ReviewMsg> {
        let mut attrs_combined = self.payload.extra_attrs.clone();
        attrs_combined.extend(self.session_attrs.clone());
        let attrs_text = if attrs_combined.is_empty() {
            "none".to_string()
        } else {
            attrs_combined
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        };

        let preview_btn = ui::button(if self.previewing {
            "Stop preview"
        } else {
            "Preview"
        })
        .key("preview")
        .icon(if self.previewing { "stop" } else { "play" })
        .size(ButtonSize::Sm)
        .keys(["p"])
        .on_click(ReviewMsg::Preview);

        let action_row = ui::row()
            .key("actions")
            .wrap(true)
            .gap("xs")
            .child(preview_btn)
            .child(
                ui::button("As-Is")
                    .key("as_is")
                    .size(ButtonSize::Sm)
                    .keys(["u"])
                    .on_click(ReviewMsg::ApplyAsIs),
            )
            .child(
                ui::button("MBID…")
                    .key("mbid")
                    .size(ButtonSize::Sm)
                    .keys(["m"])
                    .on_click(ReviewMsg::OpenMbidPrompt),
            )
            .child(
                ui::button("Attr…")
                    .key("attr")
                    .size(ButtonSize::Sm)
                    .keys(["s"])
                    .on_click(ReviewMsg::OpenAttrPrompt),
            )
            .child(
                ui::button("Keep")
                    .key("keep")
                    .variant("quiet")
                    .size(ButtonSize::Sm)
                    .keys(["n"])
                    .on_click(ReviewMsg::KeepNext),
            )
            .child(
                ui::button("Skip")
                    .key("skip")
                    .variant("danger")
                    .size(ButtonSize::Sm)
                    .keys(["x"])
                    .on_click(ReviewMsg::Skip),
            );

        if let Some(cand) = self.payload.candidates.get(self.selected_candidate) {
            let year = cand
                .release
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "----".to_string());
            let mut kv = ui::kv()
                .item("Artist", cand.release.album_artist.clone())
                .item("Year", mono_span(year))
                .item(
                    "Match",
                    mono_span(format!(
                        "{:.0}% ({} paired, {} unmatched)",
                        cand.score * 100.0,
                        cand.mappings.len(),
                        cand.unmatched_incoming
                    )),
                )
                .item("MBID", mono_span(cand.release.mb_release_id.clone()));
            if let Some(label) = &cand.release.label {
                kv = kv.item("Label", label.clone());
            }
            if !cand.reasons.is_empty() {
                kv = kv.item("Notes", cand.reasons.join("; "));
            }
            kv = kv.item("Attrs", mono_span(attrs_text));

            ui::card()
                .head(cand.release.title.clone())
                .meta(format!(
                    "Candidate #{} of {}",
                    self.selected_candidate + 1,
                    self.payload.candidates.len()
                ))
                .end(
                    ui::button("Apply")
                        .key("apply")
                        .variant("primary")
                        .size(ButtonSize::Sm)
                        .keys(["a"])
                        .on_click(ReviewMsg::ApplySelected),
                )
                .child(kv.key("kv"))
                .child(action_row)
        } else {
            let local_album = self
                .payload
                .group
                .majority_album()
                .unwrap_or_else(|| "Untitled folder".to_string());
            let local_artist = self
                .payload
                .group
                .majority_album_artist()
                .unwrap_or_else(|| "Unknown Artist".to_string());
            let kv = ui::kv()
                .item("Local Artist", local_artist)
                .item(
                    "Files",
                    mono_span(self.payload.group.files.len().to_string()),
                )
                .item("Attrs", mono_span(attrs_text));
            ui::card()
                .head(local_album)
                .meta("No MusicBrainz candidate matched")
                .end(
                    ui::button("Import As-Is")
                        .key("apply_asis")
                        .variant("primary")
                        .size(ButtonSize::Sm)
                        .keys(["u"])
                        .on_click(ReviewMsg::ApplyAsIs),
                )
                .child(kv.key("kv"))
                .child(action_row)
        }
    }

    fn pairing_table(&self) -> Option<ui::Table<ReviewMsg>> {
        let cand = self.payload.candidates.get(self.selected_candidate)?;
        let map_by_inc: HashMap<usize, _> = cand
            .mappings
            .iter()
            .map(|m| (m.incoming_index, m))
            .collect();

        let mut table = ui::table()
            .key("pairings")
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(
                Column::new("local", "Incoming File")
                    .grow(1.0)
                    .priority(6.0),
            )
            .col(Column::new("matched", "Candidate Track").priority(5.0))
            .col(
                Column::new("delta", "Δ Len")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(Column::new("sim", "Fit").priority(4.0));

        for (idx, file) in self.payload.group.files.iter().enumerate() {
            let local_label = match (&file.artist, &file.title) {
                (Some(a), Some(t)) => format!("{a} — {t}"),
                (_, Some(t)) => t.clone(),
                _ => file.file_name.clone(),
            };
            let (matched_text, delta_text, fit_badge) = if let Some(m) = map_by_inc.get(&idx) {
                let cat = cand.release.tracks.get(m.catalog_index);
                let title = cat
                    .map(|t| format!("{:02} {}", t.track_number, t.title))
                    .unwrap_or_else(|| "?".to_string());
                let delta = m
                    .duration_delta_ms
                    .map(|ms| format!("±{:.1}s", ms as f64 / 1000.0))
                    .unwrap_or_else(|| "--".to_string());
                let badge = BadgeSpec::new(format!("{:.0}%", m.title_similarity * 100.0))
                    .tone(confidence_tone(m.title_similarity));
                (title, delta, badge)
            } else {
                (
                    "(unmatched)".to_string(),
                    format_duration(file.length_ms),
                    BadgeSpec::new("miss").tone(Tone::Error),
                )
            };
            table = table.row(
                TableRow::new(format!("p{idx}"))
                    .cell("num", format!("{:02}", idx + 1))
                    .cell("local", local_label)
                    .cell("matched", matched_text)
                    .cell("delta", delta_text)
                    .cell("sim", fit_badge),
            );
        }
        Some(table)
    }

    fn incoming_only_table(&self) -> ui::Table<ReviewMsg> {
        let mut table = ui::table()
            .key("incoming")
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(Column::new("title", "Title").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(5.0))
            .col(
                Column::new("len", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            );
        for (idx, file) in self.payload.group.files.iter().enumerate() {
            table = table.row(
                TableRow::new(format!("inc{idx}"))
                    .cell("num", format!("{:02}", idx + 1))
                    .cell(
                        "title",
                        file.title.clone().unwrap_or_else(|| file.file_name.clone()),
                    )
                    .cell("artist", file.artist.clone().unwrap_or_else(|| "?".into()))
                    .cell("len", format_duration(file.length_ms)),
            );
        }
        table
    }

    fn prompt_strip(&self, prompt: &PromptState) -> ui::Card<ReviewMsg> {
        let (head, placeholder) = match prompt.kind {
            PromptKind::Mbid => (
                "Attach MusicBrainz Release MBID",
                "Paste release UUID (e.g. 5a8b6d54-…)",
            ),
            PromptKind::Attr => (
                "Attach Release Attribute",
                "key=value (e.g. soundtrack=game)",
            ),
        };
        let buttons = ui::row()
            .gap("sm")
            .child(
                ui::button("Cancel")
                    .key("cancel")
                    .variant("quiet")
                    .size(ButtonSize::Md)
                    .keys(["esc"])
                    .on_click(ReviewMsg::PromptCancel),
            )
            .child(
                ui::button("Confirm")
                    .key("ok")
                    .variant("primary")
                    .size(ButtonSize::Md)
                    .keys(["enter"])
                    .on_click(ReviewMsg::PromptSubmit),
            );
        ui::card()
            .key("prompt_card")
            .tone(Tone::Accent)
            .head(head)
            .end(buttons)
            .child(
                ui::input()
                    .key("prompt_input")
                    .text(prompt.text.clone())
                    .cursor(prompt.utf16_cursor())
                    .placeholder(placeholder)
                    .mono(true)
                    .clear(true)
                    .on_focus(ReviewMsg::FocusPrompt)
                    .on_action("clear", ReviewMsg::PromptClear),
            )
    }

    fn legend(&self) -> ui::Row<ReviewMsg> {
        let key = |k: &str| ui::span(k).style("key");
        let muted = |t: &str| ui::span(t).style("muted");
        let keys = if self.prompt.is_some() {
            spans![
                key("enter"),
                muted(" submit  "),
                key("esc"),
                muted(" cancel")
            ]
        } else {
            spans![
                key("j"),
                key("k"),
                muted(" candidate  "),
                key("a"),
                muted(" apply  "),
                key("p"),
                muted(" preview  "),
                key("u"),
                muted(" as-is  "),
                key("m"),
                muted(" mbid  "),
                key("s"),
                muted(" attr  "),
                key("n"),
                muted(" keep  "),
                key("x"),
                muted(" skip  "),
                key("q"),
                muted(" quit"),
            ]
        };
        let note_node = if self.note.is_empty() {
            ui::text(muted("Ready")).key("note")
        } else if self.note_error {
            ui::text(ui::span(self.note.clone()).style("error")).key("note")
        } else {
            ui::text(ui::span(self.note.clone()).style("success")).key("note")
        };
        ui::row()
            .key("legend")
            .justify("between")
            .align("center")
            .child(ui::text(keys).key("keys"))
            .child(note_node)
    }
}

/// Runs the interactive TSP review UI when connected to a TSP-capable terminal (Tern).
/// Returns `Ok(true)` if the session ran, or `Ok(false)` if TSP is unavailable so the
/// caller can fall back to plain stdin/stdout review.
#[allow(clippy::too_many_arguments)]
pub fn run_tsp_review(
    store: &mut Store,
    config: &Config,
    root: &Path,
    cache_dir: &Path,
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
    base_attrs: &[(String, String)],
    pending: &[ReviewSummary],
) -> Result<bool, String> {
    let Some(mut session) = Session::<ReviewMsg>::connect(Options::new().app("clio-review"))
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };

    let sf = session
        .open(
            SurfaceOptions::screen()
                .title("Clio Review")
                .font(Font::Sans),
        )
        .map_err(|e| e.to_string())?;
    let http = CachedHttpClient::new(Some(cache_dir)).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))?;

    let mut applied_count = 0usize;
    let mut skipped_count = 0usize;
    let mut quit_all = false;

    for (idx, item) in pending.iter().enumerate() {
        let (row, payload) = load_review_payload(store, item.id).map_err(|e| e.to_string())?;
        let mut screen = ReviewScreen::new(idx, pending.len(), row, payload, base_attrs);
        session
            .render(sf, screen.view(false))
            .map_err(|e| e.to_string())?;

        loop {
            let Some(input) = session.next(None).map_err(|e| e.to_string())? else {
                continue;
            };

            let action: Option<ReviewMsg> = match input {
                Input::Msg(msg, _) => Some(msg),
                Input::Key(key) => {
                    if let Some(prompt) = &mut screen.prompt {
                        if key.is("escape") {
                            Some(ReviewMsg::PromptCancel)
                        } else if key.is("ctrl+c") {
                            Some(ReviewMsg::Quit)
                        } else if key.is("enter") {
                            Some(ReviewMsg::PromptSubmit)
                        } else {
                            match key.name.as_str() {
                                "backspace" => prompt.backspace(),
                                "delete" => prompt.delete(),
                                "left" => prompt.cursor = prompt.cursor.saturating_sub(1),
                                "right" => {
                                    prompt.cursor =
                                        (prompt.cursor + 1).min(prompt.text.chars().count())
                                }
                                "home" => prompt.cursor = 0,
                                "end" => prompt.cursor = prompt.text.chars().count(),
                                "paste" => {
                                    prompt.insert(key.text.as_deref().unwrap_or_default());
                                }
                                _ => {
                                    if let Some(t) = key.typed() {
                                        prompt.insert(t);
                                    } else {
                                        continue;
                                    }
                                }
                            }
                            None
                        }
                    } else if key.is("q") || key.is("escape") || key.is("ctrl+c") {
                        Some(ReviewMsg::Quit)
                    } else if key.is("j") || key.is("down") {
                        screen.move_candidate(1);
                        None
                    } else if key.is("k") || key.is("up") {
                        screen.move_candidate(-1);
                        None
                    } else if key.is("a") || key.is("enter") {
                        Some(ReviewMsg::ApplySelected)
                    } else if key.is("u") {
                        Some(ReviewMsg::ApplyAsIs)
                    } else if key.is("p") || key.is("space") {
                        Some(ReviewMsg::Preview)
                    } else if key.is("m") {
                        Some(ReviewMsg::OpenMbidPrompt)
                    } else if key.is("s") {
                        Some(ReviewMsg::OpenAttrPrompt)
                    } else if key.is("n") {
                        Some(ReviewMsg::KeepNext)
                    } else if key.is("x") {
                        Some(ReviewMsg::Skip)
                    } else {
                        continue;
                    }
                }
                Input::Event(_) | Input::Clipboard(_) => continue,
            };

            let mut advance_item = false;
            if let Some(msg) = action {
                match msg {
                    ReviewMsg::SelectCandidate(i) => {
                        if i < screen.payload.candidates.len() {
                            screen.selected_candidate = i;
                        }
                    }
                    ReviewMsg::ApplySelected => {
                        if screen.payload.candidates.is_empty() {
                            screen.set_note(
                                "No candidate selected — press `m` for MBID or `u` for As-Is.",
                                true,
                            );
                        } else {
                            match apply_review_candidate(
                                store,
                                config,
                                root,
                                screen.row.id,
                                screen.selected_candidate,
                                &screen.session_attrs,
                                Some(&http),
                            ) {
                                Ok(_) => {
                                    applied_count += 1;
                                    advance_item = true;
                                }
                                Err(e) => screen.set_note(format!("Apply failed: {e}"), true),
                            }
                        }
                    }
                    ReviewMsg::ApplyAsIs => {
                        match apply_review_as_is(
                            store,
                            config,
                            root,
                            screen.row.id,
                            &screen.session_attrs,
                        ) {
                            Ok(_) => {
                                applied_count += 1;
                                advance_item = true;
                            }
                            Err(e) => screen.set_note(format!("As-Is import failed: {e}"), true),
                        }
                    }
                    ReviewMsg::Preview => {
                        if screen.previewing {
                            let _ = rt.block_on(send_request(
                                socket_path,
                                spawn_ctx,
                                &DaemonRequest::Stop,
                            ));
                            screen.previewing = false;
                            screen.set_note("Preview stopped.", false);
                        } else if let Some(first) = screen.payload.group.files.first() {
                            match rt.block_on(send_request(
                                socket_path,
                                spawn_ctx,
                                &DaemonRequest::PreviewFile {
                                    path: first.abs_path.clone(),
                                },
                            )) {
                                Ok(crate::daemon::DaemonResponse::Ok { .. }) => {
                                    screen.previewing = true;
                                    screen
                                        .set_note(format!("Previewing {}", first.file_name), false);
                                }
                                Ok(crate::daemon::DaemonResponse::Err { message }) => {
                                    screen.set_note(message, true);
                                }
                                Err(e) => screen.set_note(format!("Preview error: {e}"), true),
                            }
                        }
                    }
                    ReviewMsg::OpenMbidPrompt => {
                        screen.prompt = Some(PromptState::new(PromptKind::Mbid));
                        let _ = session.focus(sf, Some(PROMPT_INPUT_ID));
                    }
                    ReviewMsg::OpenAttrPrompt => {
                        screen.prompt = Some(PromptState::new(PromptKind::Attr));
                        let _ = session.focus(sf, Some(PROMPT_INPUT_ID));
                    }
                    ReviewMsg::FocusPrompt => {
                        let _ = session.focus(sf, Some(PROMPT_INPUT_ID));
                    }
                    ReviewMsg::PromptClear => {
                        if let Some(p) = &mut screen.prompt {
                            p.text.clear();
                            p.cursor = 0;
                        }
                    }
                    ReviewMsg::PromptCancel => {
                        screen.prompt = None;
                        let _ = session.focus(sf, None);
                    }
                    ReviewMsg::PromptSubmit => {
                        if let Some(prompt) = screen.prompt.take() {
                            let _ = session.focus(sf, None);
                            let val = prompt.text.trim();
                            if !val.is_empty() {
                                match prompt.kind {
                                    PromptKind::Mbid => {
                                        match add_review_mbid_candidate(
                                            store,
                                            screen.row.id,
                                            val,
                                            &http,
                                        ) {
                                            Ok(updated) => {
                                                screen.payload = updated;
                                                screen.selected_candidate = 0;
                                                screen.set_note(
                                                    "Loaded MusicBrainz release as candidate #1.",
                                                    false,
                                                );
                                            }
                                            Err(e) => {
                                                screen.set_note(format!("MBID lookup: {e}"), true)
                                            }
                                        }
                                    }
                                    PromptKind::Attr => match AttrEdit::parse_set(val) {
                                        Ok(AttrEdit {
                                            key,
                                            value: Some(v),
                                        }) => {
                                            screen.session_attrs.push((key.clone(), v.clone()));
                                            screen.set_note(format!("Added {key}={v}"), false);
                                        }
                                        Ok(_) => screen.set_note("Empty attribute ignored.", true),
                                        Err(e) => screen.set_note(e.to_string(), true),
                                    },
                                }
                            }
                        }
                    }
                    ReviewMsg::KeepNext => {
                        advance_item = true;
                    }
                    ReviewMsg::Skip => match skip_review_item(store, screen.row.id) {
                        Ok(()) => {
                            skipped_count += 1;
                            advance_item = true;
                        }
                        Err(e) => screen.set_note(format!("Skip failed: {e}"), true),
                    },
                    ReviewMsg::Quit => {
                        quit_all = true;
                        advance_item = true;
                    }
                }
            }

            if advance_item {
                if screen.previewing {
                    let _ = rt.block_on(send_request(socket_path, spawn_ctx, &DaemonRequest::Stop));
                }
                break;
            }

            session
                .render(sf, screen.view(false))
                .map_err(|e| e.to_string())?;
        }

        if quit_all {
            break;
        }
    }

    session.close().map_err(|e| e.to_string())?;
    println!("Review session finished: {applied_count} imported, {skipped_count} skipped.");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ImportMode;
    use crate::matcher::{IncomingFileSummary, IncomingGroup, MatchCandidate, TrackMapping};
    use crate::model::ProvenanceSource;
    use crate::provider::{CatalogRelease, CatalogTrack};
    use std::path::PathBuf;

    #[test]
    fn review_screen_view_reconciles_with_and_without_prompt() {
        let row = ReviewRow {
            id: 7,
            source_dir: "/incoming/Tyranny".to_string(),
            status: "pending".to_string(),
            reason: "low_confidence".to_string(),
            best_score: Some(0.82),
            payload_json: "{}".to_string(),
            created_at: 0,
            updated_at: 0,
        };
        let payload = ReviewItemPayload {
            group: IncomingGroup {
                source_dir: PathBuf::from("/incoming/Tyranny"),
                files: vec![IncomingFileSummary {
                    abs_path: PathBuf::from("/incoming/Tyranny/01.flac"),
                    file_name: "01.flac".to_string(),
                    title: Some("Terratus".to_string()),
                    artist: Some("Justin Bell".to_string()),
                    album: Some("Tyranny".to_string()),
                    album_artist: Some("Justin Bell".to_string()),
                    disc_number: Some(1),
                    track_number: Some(1),
                    year: Some(2016),
                    length_ms: 142_000,
                    mb_release_id: None,
                    mb_recording_id: None,
                    acoustid_id: None,
                    fingerprint: None,
                }],
                local_cover: None,
            },
            candidates: vec![MatchCandidate {
                release: CatalogRelease {
                    mb_release_id: "12345678-1234-1234-1234-123456789abc".to_string(),
                    mb_release_group_id: None,
                    title: "Tyranny (Original Soundtrack)".to_string(),
                    album_artist: "Justin Bell".to_string(),
                    album_artists: vec!["Justin Bell".to_string()],
                    mb_album_artist_ids: Vec::new(),
                    year: Some(2016),
                    original_year: Some(2016),
                    label: Some("Paradox Interactive".to_string()),
                    catalog_number: None,
                    country: None,
                    idiom_hint: None,
                    tracks: vec![CatalogTrack {
                        disc_number: 1,
                        disc_total: 1,
                        track_number: 1,
                        track_total: 1,
                        title: "Terratus".to_string(),
                        artist: "Justin Bell".to_string(),
                        artists: vec!["Justin Bell".to_string()],
                        mb_artist_ids: Vec::new(),
                        length_ms: Some(142_500),
                        mb_recording_id: None,
                        mb_track_id: None,
                        isrc: None,
                        work: None,
                        mb_work_id: None,
                        work_composer: None,
                        credits: Vec::new(),
                    }],
                    source: ProvenanceSource::MusicBrainz,
                },
                score: 0.82,
                mappings: vec![TrackMapping {
                    incoming_index: 0,
                    catalog_index: 0,
                    title_similarity: 1.0,
                    duration_delta_ms: Some(500),
                }],
                unmatched_incoming: 0,
                missing_catalog: 0,
                reasons: vec!["title match".to_string()],
            }],
            mode: ImportMode::Reflink,
            extra_attrs: Vec::new(),
        };

        let mut screen = ReviewScreen::new(0, 2, row, payload, &[]);
        let v1 = screen.view(false);
        assert!(tern_sdk::reconcile::Doc::from_view(v1.clone()).is_ok());
        assert!(v1.plain(100).contains("Tyranny"));

        screen.prompt = Some(PromptState::new(PromptKind::Attr));
        screen.prompt.as_mut().unwrap().insert("soundtrack=game");
        let v2 = screen.view(false);
        assert!(tern_sdk::reconcile::Doc::from_view(v2.clone()).is_ok());
        assert!(v2.plain(100).contains("Attach Release Attribute"));
    }
}
