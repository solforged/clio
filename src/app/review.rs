//! The review of an album's tags against MusicBrainz: the releases the
//! album may be, which file is which track of the chosen one and what that
//! would change, and the write.

use std::{sync::Arc, thread};

use anyhow::{Result, ensure};
use tern_sdk::{
    Key, nodes, spans,
    ui::{self, Column, Node, TableRow, TextAlign, TextCell, Tone},
};

use super::{App, Handled, Msg, Note, Tab, Wake, details, or};
use crate::{
    counted,
    library::{Library, Track},
    musicbrainz::{Candidate, Release},
    retag::{self, Change, Match, Written},
    scan::{self, Progress, Summary},
};

/// An album's tags under review.
pub(super) struct Review {
    album: String,
    album_artist: String,
    /// The album's files.
    files: Vec<Track>,
    /// The releases MusicBrainz found, once it answered.
    candidates: Option<Vec<Candidate>>,
    /// The candidate looked at.
    chosen: usize,
    /// That candidate held against the files, once its tracks are here.
    compared: Option<Compared>,
    /// The file selected.
    selected: usize,
    /// The question MusicBrainz has not answered yet. Questions are
    /// numbered, so that the answer to an earlier one is not taken for it.
    waiting: Option<u64>,
    /// The tags are being written.
    writing: bool,
}

/// A release held against an album's files.
struct Compared {
    release: Release,
    matches: Vec<Match>,
    /// What the release would change in each file, in the order of
    /// `matches`.
    changes: Vec<Vec<Change>>,
    /// How many of the files are tracks of the release.
    matched: usize,
}

impl App {
    /// Opens the review of the selected album, and asks MusicBrainz which
    /// releases it may be.
    pub(super) fn look_up(&mut self) -> Result<()> {
        if self.tab != Tab::Albums {
            return Ok(());
        }
        let Some(album) = self.albums.current() else {
            return Ok(());
        };
        let files = self
            .library
            .album_files(&album.album, &album.album_artist)?;
        ensure!(
            !files.is_empty(),
            "{} has no files here: its tags are its server's",
            album.album
        );
        let (name, artist, count) = (album.album.clone(), album.album_artist.clone(), files.len());
        self.asked += 1;
        let question = self.asked;
        self.review = Some(Review {
            album: name.clone(),
            album_artist: artist.clone(),
            files,
            candidates: None,
            chosen: 0,
            compared: None,
            selected: 0,
            waiting: Some(question),
            writing: false,
        });
        let (musicbrainz, mailbox) = (Arc::clone(&self.musicbrainz), self.mailbox.clone());
        thread::spawn(move || {
            let found = musicbrainz.search(&name, &artist, count);
            mailbox.post(Wake::Candidates(question, found));
        });
        Ok(())
    }

    /// Takes in the releases MusicBrainz found, and asks for the first.
    pub(super) fn candidates(
        &mut self,
        question: u64,
        found: Result<Vec<Candidate>>,
    ) -> Result<()> {
        let Some(review) = self.review.as_mut().filter(|r| r.waiting == Some(question)) else {
            return Ok(());
        };
        review.waiting = None;
        match found {
            Ok(found) => {
                review.candidates = Some(found);
                self.choose(0);
                Ok(())
            }
            // Without releases there is nothing to review.
            Err(e) => {
                self.review = None;
                Err(e)
            }
        }
    }

    /// Looks at candidate `at`, if there is one: asks MusicBrainz for its
    /// tracks.
    pub(super) fn choose(&mut self, at: usize) {
        let Some(review) = self.review.as_mut().filter(|r| !r.writing) else {
            return;
        };
        let Some(candidate) = review.candidates.as_ref().and_then(|found| found.get(at)) else {
            return;
        };
        let id = candidate.id.clone();
        self.asked += 1;
        let question = self.asked;
        review.chosen = at;
        review.compared = None;
        review.selected = 0;
        review.waiting = Some(question);
        let (musicbrainz, mailbox) = (Arc::clone(&self.musicbrainz), self.mailbox.clone());
        thread::spawn(move || {
            let release = musicbrainz.release(&id);
            mailbox.post(Wake::Release(question, release));
        });
    }

    /// Takes in a release with its tracks, and holds it against the files.
    pub(super) fn release(&mut self, question: u64, release: Result<Release>) -> Result<()> {
        let Some(review) = self.review.as_mut().filter(|r| r.waiting == Some(question)) else {
            return Ok(());
        };
        review.waiting = None;
        let release = release?;
        let matches = retag::compare(review.files.clone(), &release);
        review.compared = Some(Compared {
            changes: matches.iter().map(Match::changes).collect(),
            matched: matches.iter().filter(|found| found.tags.is_some()).count(),
            release,
            matches,
        });
        Ok(())
    }

    /// Writes the reviewed tags on a thread, then has the library read the
    /// files again.
    pub(super) fn write_tags(&mut self) -> Result<()> {
        let roots = self.folders()?;
        let Some(review) = self.review.as_mut().filter(|r| !r.writing) else {
            return Ok(());
        };
        let Some(compared) = review.compared.as_ref().filter(|c| c.matched > 0) else {
            return Ok(());
        };
        // The write ends in a scan, and a scan has the library to itself.
        ensure!(self.scan.is_none(), "wait for the scan to finish");
        self.scan = Some(Progress { done: 0, total: 0 });
        review.writing = true;
        let matches = compared.matches.clone();
        let (database, mailbox) = (self.database.clone(), self.mailbox.clone());
        thread::spawn(move || {
            let written = retag::write(&matches);
            let scanned = Library::open(&database).and_then(|mut library| {
                scan::scan(&mut library, &roots, |progress| {
                    mailbox.post(Wake::Scanning(progress));
                })
            });
            mailbox.post(Wake::Tagged(written, scanned));
        });
        Ok(())
    }

    /// Takes in what a write did: back to the listing, with the new tags.
    pub(super) fn tagged(&mut self, written: &Written, scanned: Result<Summary>) -> Result<()> {
        self.scan = None;
        self.review = None;
        let mut text = format!(
            "Wrote the tags of {}",
            counted(written.files as u64, "file")
        );
        if let Some((_, why)) = written.failed.first() {
            text.push_str(&format!(", not of {}: {why}", written.failed.len()));
        }
        self.note = Note {
            text,
            error: !written.failed.is_empty(),
        };
        scanned?;
        self.stats = self.library.stats()?;
        self.reload()
    }

    /// Selects file `at` of the review, if it has one.
    pub(super) fn select_file(&mut self, at: usize) {
        if let Some(review) = &mut self.review
            && let Some(compared) = &review.compared
            && at < compared.matches.len()
        {
            review.selected = at;
        }
    }

    /// Applies a key while a review is shown.
    pub(super) fn review_key(&mut self, key: &Key) -> Result<Handled> {
        let Some(review) = &self.review else {
            return Ok(Handled::No);
        };
        let (chosen, selected) = (review.chosen, review.selected);
        let candidates = review.candidates.as_ref().map_or(0, Vec::len);
        match key.name.as_str() {
            "escape" => self.review = None,
            // The next release, or the previous one, wrapping around.
            "tab" if candidates > 0 => {
                let by = if key.shift { candidates - 1 } else { 1 };
                self.choose((chosen + by) % candidates);
            }
            "up" => self.select_file(selected.saturating_sub(1)),
            "down" => self.select_file(selected + 1),
            _ => match key.typed() {
                Some("q") => return Ok(Handled::Quit),
                Some("k") => self.select_file(selected.saturating_sub(1)),
                Some("j") => self.select_file(selected + 1),
                Some("w") => self.write_tags()?,
                _ => return Ok(Handled::No),
            },
        }
        Ok(Handled::Yes)
    }
}

impl Review {
    /// The review's page: what is reviewed and what to do with it, the
    /// releases, and the files of the album held against the chosen one.
    pub(super) fn view(&self) -> Vec<Node<Msg>> {
        let mut page: Vec<Node<Msg>> = nodes![self.title()];
        match &self.candidates {
            None => page.push(
                ui::skeleton()
                    .key("searching")
                    .shape("rows")
                    .rows(4u32)
                    .into(),
            ),
            Some(found) if found.is_empty() => page.push(
                ui::empty("No release found")
                    .key("none")
                    .icon("search")
                    .text(format!(
                        "MusicBrainz knows no release named like {}.",
                        self.album
                    ))
                    .into(),
            ),
            Some(found) => {
                page.push(self.releases(found).into());
                page.extend(self.files());
            }
        }
        page
    }

    /// The album under review, then Back and Write tags.
    fn title(&self) -> ui::Row<Msg> {
        let name = ui::text(spans![
            ui::span("Tags of ").style("muted"),
            ui::span(self.album.as_str()).style("strong"),
            "   ",
            ui::span(format!(
                "{} · {}",
                or(&self.album_artist, "Unknown artist"),
                counted(self.files.len() as u64, "file")
            ))
            .style("muted")
        ])
        .key("name");
        let nothing = self.compared.as_ref().is_none_or(|c| c.matched == 0);
        let actions = nodes![
            ui::button("Back")
                .key("back")
                .size("sm")
                .keys(["esc"])
                .on_click(Msg::Back),
            ui::button("Write tags")
                .key("write")
                .variant("primary")
                .size("sm")
                .keys(["w"])
                .busy(self.writing)
                .disabled(nothing)
                .on_click(Msg::WriteTags),
        ];
        ui::row()
            .key("review")
            .justify("between")
            .align("center")
            .gap("md")
            .child(name)
            .child(ui::row().key("actions").gap("sm").children(actions))
    }

    /// The releases found, the chosen one selected.
    fn releases(&self, found: &[Candidate]) -> ui::Table<Msg> {
        let mut table = ui::table()
            .key("releases")
            .selectable(true)
            .selected(self.chosen.to_string())
            .on_select(|id| Msg::Release(id.to_owned()))
            .col(Column::new("release", "Release").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(4.0))
            .col(Column::new("date", "Date").mono(true).priority(3.0))
            .col(Column::new("country", "Country").priority(1.0))
            .col(Column::new("status", "Status").priority(2.0))
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (at, candidate) in found.iter().enumerate() {
            table = table.row(
                TableRow::new(at.to_string())
                    .cell("release", candidate.title.as_str())
                    .cell("artist", candidate.artist.as_str())
                    .cell("date", candidate.date.as_str())
                    .cell("country", candidate.country.as_str())
                    .cell("status", candidate.status.as_str())
                    .cell("tracks", candidate.tracks.to_string()),
            );
        }
        table
    }

    /// What writing would do, then the files over the selected one's
    /// changes: a stacked split, as the listings are.
    fn files(&self) -> Vec<Node<Msg>> {
        let Some(compared) = &self.compared else {
            return if self.waiting.is_some() {
                nodes![ui::skeleton().key("loading").shape("rows").rows(8u32)]
            } else {
                nodes![
                    ui::empty("The release did not load")
                        .key("unloaded")
                        .text("Pick it again, or another.")
                ]
            };
        };
        let mut table = ui::table()
            .key("table")
            .selectable(true)
            .selected(self.selected.to_string())
            .on_select(|id| Msg::File(id.to_owned()))
            .col(Column::new("file", "File").grow(1.0).priority(6.0))
            .col(
                Column::new("track", "Track")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(Column::new("title", "Title there").grow(1.0).priority(5.0))
            .col(Column::new("changes", "Changes").priority(2.0))
            .col(
                Column::new("fit", "Alike")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            );
        for (at, (found, changes)) in compared.matches.iter().zip(&compared.changes).enumerate() {
            let row = TableRow::new(at.to_string()).cell("file", file_name(&found.track));
            let row = match &found.tags {
                Some(tags) => {
                    let names: Vec<&str> = changes.iter().map(|change| change.tag).collect();
                    row.cell("track", place(tags.disc_no, tags.track_no))
                        .cell("title", tags.title.as_str())
                        .cell("changes", names.join(", "))
                        .cell("fit", percent(found.fit))
                }
                None => row.cell(
                    "title",
                    TextCell::new("No track like it").dot(Tone::Warning),
                ),
            };
            table = table.row(row);
        }
        let mut panes: Vec<Node<Msg>> = nodes![table];
        if let Some(found) = compared.matches.get(self.selected) {
            let detail = file_detail(found, &compared.changes[self.selected]);
            panes.push(detail.key("detail").into());
        }
        nodes![
            ui::text(ui::span(compared.summary()).style("muted")).key("summary"),
            ui::split()
                .key("files")
                .dir("col")
                .grow(1.0)
                .sizes(vec![0.9, 0.1])
                .prop("min", ["8lines", "6lines"])
                .children(panes),
        ]
    }
}

impl Compared {
    /// What writing would do, in a sentence: how many files are tracks of
    /// the release, and how many each tag changes in.
    fn summary(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for change in self.changes.iter().flatten() {
            match counts.iter_mut().find(|(tag, _)| *tag == change.tag) {
                Some((_, files)) => *files += 1,
                None => counts.push((change.tag, 1)),
            }
        }
        let counts: Vec<String> = counts
            .iter()
            .map(|(tag, files)| format!("{} in {files}", tag.to_lowercase()))
            .collect();
        let changes = if counts.is_empty() {
            "changes none of the tags listed".to_owned()
        } else {
            format!("changes {}", counts.join(", "))
        };
        let are = if self.matched == 1 {
            "is a track"
        } else {
            "are tracks"
        };
        format!(
            "{} of {} {are} of {}. Writing {changes}, and notes the MusicBrainz ids of the \
             release and the recording in every file it writes.",
            self.matched,
            counted(self.matches.len() as u64, "file"),
            self.release.title,
        )
    }
}

/// The selected file's details: which track it was taken for, and each tag
/// that would change, as it is and as it would be.
fn file_detail(found: &Match, changes: &[Change]) -> ui::Col<Msg> {
    let meta = match &found.tags {
        Some(tags) => format!(
            "track {} of the release, {} alike",
            place(tags.disc_no, tags.track_no),
            percent(found.fit)
        ),
        None => "no track of the release is like it: its tags stay".to_owned(),
    };
    let mut facts = ui::kv();
    for change in changes {
        facts = facts.item(
            change.tag,
            spans![
                ui::span(or(&change.from, "none")).style("muted"),
                " → ",
                change.to.as_str()
            ],
        );
    }
    details(file_name(&found.track), &meta, Vec::new(), facts)
}

/// The name of `track`'s file.
fn file_name(track: &Track) -> &str {
    track.path.rsplit('/').next().unwrap_or_default()
}

/// A track's place in a release: `7`, or `2-07` with a disc.
fn place(disc: Option<u32>, number: u32) -> String {
    match disc {
        Some(disc) => format!("{disc}-{number:02}"),
        None => number.to_string(),
    }
}

/// A fit as a percentage: `98%`.
fn percent(fit: f64) -> String {
    format!("{:.0}%", fit * 100.0)
}
