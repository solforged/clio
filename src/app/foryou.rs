//! The For you tab: the playlists ListenBrainz made for the connected
//! account, and the recordings of the one opened, each beside the library's
//! track for it. What the library has plays; the rest is there to read.

use std::{sync::Arc, thread};

use anyhow::{Result, ensure};
use tern_sdk::{
    nodes,
    ui::{self, Column, Node, TableRow, TextAlign, TextCell},
};

use super::{App, Msg, Wake, clock, details, mono, or};
use crate::{
    control,
    library::Library,
    listenbrainz::{ListenBrainz, Playlist, Recording},
};

/// What the For you tab shows.
#[derive(Default)]
pub(super) struct ForYou {
    /// The connected account, as of the last time the tab was shown.
    account: Option<Arc<ListenBrainz>>,
    /// The playlists made for it, once ListenBrainz sent them.
    playlists: Option<Vec<Playlist>>,
    /// ListenBrainz has yet to answer about the playlists.
    asking: bool,
    /// The playlist selected.
    selected: usize,
    /// The playlist opened, in place of the list of them.
    opened: Option<Opened>,
}

/// An opened playlist.
struct Opened {
    /// Without its recordings until ListenBrainz sent them.
    playlist: Playlist,
    /// The library's track for each recording, where it has one.
    found: Vec<Option<i64>>,
    /// The recording selected.
    selected: usize,
    /// The question ListenBrainz has not answered yet. Questions are
    /// numbered, so that the answer to an earlier one is not taken for it.
    waiting: Option<u64>,
}

impl ForYou {
    /// Where the shown listing is, the opened playlist or the list of them:
    /// the selected row, and how many rows there are.
    pub(super) fn place(&self) -> (usize, usize) {
        match &self.opened {
            Some(opened) => (opened.selected, opened.playlist.recordings.len()),
            None => (self.selected, self.playlists.as_ref().map_or(0, Vec::len)),
        }
    }

    /// Selects row `row` of the shown listing.
    pub(super) const fn select(&mut self, row: usize) {
        match &mut self.opened {
            Some(opened) => opened.selected = row,
            None => self.selected = row,
        }
    }

    /// Back from the opened playlist to the list of them.
    pub(super) fn close(&mut self) {
        self.opened = None;
    }

    /// Looks in `library` for the opened playlist's recordings.
    pub(super) fn find(&mut self, library: &Library) -> Result<()> {
        if let Some(opened) = &mut self.opened {
            let finder = library.finder()?;
            let recordings = opened.playlist.recordings.iter();
            opened.found = recordings
                .map(|recording| finder.find(&recording.id, &recording.artist, &recording.title))
                .collect();
        }
        Ok(())
    }
}

impl App {
    /// The For you tab is shown: looks which account is connected, and asks
    /// ListenBrainz what it has made for it by now.
    pub(super) fn ask_for_you(&mut self) -> Result<()> {
        self.foryou.account = ListenBrainz::open(&self.library, None)?.map(Arc::new);
        let Some(account) = &self.foryou.account else {
            return Ok(());
        };
        if !self.foryou.asking {
            self.foryou.asking = true;
            let (account, mailbox) = (Arc::clone(account), self.mailbox.clone());
            thread::spawn(move || mailbox.post(Wake::Playlists(account.playlists())));
        }
        Ok(())
    }

    /// Takes in the playlists ListenBrainz made.
    pub(super) fn playlists(&mut self, found: Result<Vec<Playlist>>) -> Result<()> {
        let foryou = &mut self.foryou;
        foryou.asking = false;
        let found = found?;
        foryou.selected = foryou.selected.min(found.len().saturating_sub(1));
        foryou.playlists = Some(found);
        Ok(())
    }

    /// Enter or play in the For you tab: opens the selected playlist and
    /// asks ListenBrainz for its recordings, or plays the opened one from
    /// the selected recording.
    pub(super) fn open_for_you(&mut self) -> Result<()> {
        let foryou = &mut self.foryou;
        if foryou.opened.is_some() {
            return self.play_for_you();
        }
        let playlist = foryou.playlists.iter().flatten().nth(foryou.selected);
        let (Some(account), Some(playlist)) = (&foryou.account, playlist) else {
            return Ok(());
        };
        self.asked += 1;
        let question = self.asked;
        let (account, id) = (Arc::clone(account), playlist.id.clone());
        foryou.opened = Some(Opened {
            playlist: playlist.clone(),
            found: Vec::new(),
            selected: 0,
            waiting: Some(question),
        });
        let mailbox = self.mailbox.clone();
        thread::spawn(move || mailbox.post(Wake::Playlist(question, account.playlist(&id))));
        Ok(())
    }

    /// Takes in a playlist with its recordings, and looks for them in the
    /// library.
    pub(super) fn playlist(&mut self, question: u64, found: Result<Playlist>) -> Result<()> {
        let opened = self.foryou.opened.as_mut();
        let Some(opened) = opened.filter(|opened| opened.waiting == Some(question)) else {
            return Ok(());
        };
        match found {
            Ok(playlist) => {
                opened.playlist = playlist;
                opened.waiting = None;
                self.foryou.find(&self.library)
            }
            // Without its recordings there is nothing of it to show.
            Err(e) => {
                self.foryou.opened = None;
                Err(e)
            }
        }
    }

    /// Plays what the library has of the opened playlist, from the selected
    /// recording.
    fn play_for_you(&mut self) -> Result<()> {
        let Some(opened) = &self.foryou.opened else {
            return Ok(());
        };
        let Some(recording) = opened.playlist.recordings.get(opened.selected) else {
            return Ok(());
        };
        let here = opened.found.get(opened.selected).copied().flatten();
        ensure!(here.is_some(), "{} is not in the library", recording.title);
        // The selected track's place in the queue is the number of tracks
        // the library has of the recordings before it.
        let before = opened.found.iter().take(opened.selected).flatten().count();
        let tracks = opened.found.iter().flatten().copied().collect();
        let status = control::play(tracks, before)?;
        self.hear(status);
        Ok(())
    }

    /// The For you tab's toolbar: whose playlists these are, or the opened
    /// playlist and how much of it the library has. With no account
    /// connected there is nothing to say, and no toolbar.
    pub(super) fn for_you_bar(&self) -> Option<ui::Row<Msg>> {
        let bar = ui::row().key("bar").gap("md").align("center");
        let muted = |text: String| ui::text(ui::span(text).style("muted")).key("about");
        let Some(opened) = &self.foryou.opened else {
            let account = self.foryou.account.as_ref()?;
            let whose = format!("Made for {} by ListenBrainz", account.user());
            return Some(bar.child(muted(whose)));
        };
        let bar = bar.child(
            ui::button(opened.playlist.title.as_str())
                .key("playlist")
                .variant("quiet")
                .icon("x")
                .keys(["esc"])
                .title("Back to the playlists")
                .on_click(Msg::Playlists),
        );
        if opened.waiting.is_some() {
            return Some(bar);
        }
        let here = opened.found.iter().flatten().count();
        let all = opened.playlist.recordings.len();
        Some(bar.child(muted(format!("{here} of {all} in the library"))))
    }

    /// The For you tab's listing and the selected row's details: the opened
    /// playlist's recordings, or the playlists.
    pub(super) fn for_you(&self) -> (ui::Table<Msg>, Option<Node<Msg>>) {
        let Some(opened) = &self.foryou.opened else {
            return (self.playlists_table(), None);
        };
        let rows = opened.playlist.recordings.iter().zip(&opened.found);
        let detail = rows
            .clone()
            .nth(opened.selected)
            .map(|(recording, found)| recording_detail(recording, found.is_some()));
        let nothing = if opened.waiting.is_some() {
            "Asking ListenBrainz\u{2026}"
        } else {
            "No recordings"
        };
        let mut table = self
            .table(opened.selected, nothing.to_owned())
            .col(Column::new("title", "Title").grow(2.0).priority(6.0))
            .col(Column::new("artist", "Artist").grow(1.0).priority(4.0))
            .col(Column::new("album", "Album").grow(1.0).priority(3.0))
            .col(
                Column::new("time", "Time")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (at, (recording, found)) in rows.enumerate() {
            // What the library lacks is written muted.
            let cell = |text: &str| match found {
                Some(_) => TextCell::new(text),
                None => TextCell::new(ui::span(text).style("muted")),
            };
            let title = match found {
                Some(id) => self.marked(cell(&recording.title), *id),
                None => cell(&recording.title),
            };
            let time = recording.duration_ms.map(clock).unwrap_or_default();
            table = table.row(
                TableRow::new(at.to_string())
                    .cell("title", title)
                    .cell("artist", cell(or(&recording.artist, "Unknown artist")))
                    .cell("album", cell(&recording.album))
                    .cell("time", cell(&time)),
            );
        }
        (table, detail.map(|detail| detail.key("detail").into()))
    }

    /// The playlists table. Without playlists it says why there are none.
    fn playlists_table(&self) -> ui::Table<Msg> {
        let foryou = &self.foryou;
        let playlist = Column::new("playlist", "Playlist").grow(1.0);
        let Some(account) = &foryou.account else {
            let how = "No ListenBrainz account is connected: `clio listenbrainz COMMAND...` \
                       connects the one whose user token COMMAND prints";
            return self.table(0, how.to_owned()).col(playlist);
        };
        let nothing = match &foryou.playlists {
            Some(_) => format!(
                "ListenBrainz has made no playlist for {} yet",
                account.user()
            ),
            None if foryou.asking => "Asking ListenBrainz\u{2026}".to_owned(),
            None => "ListenBrainz did not answer: come back to this tab to ask again".to_owned(),
        };
        let mut table = self.table(foryou.selected, nothing).col(playlist);
        for (at, playlist) in foryou.playlists.iter().flatten().enumerate() {
            let row = TableRow::new(at.to_string());
            table = table.row(row.cell("playlist", playlist.title.as_str()));
        }
        table
    }
}

/// The selected recording's details: whether the library has it, Play when
/// it has, and where the recording is at MusicBrainz.
fn recording_detail(recording: &Recording, here: bool) -> ui::Col<Msg> {
    let mut facts = ui::kv();
    if !recording.album.is_empty() {
        facts = facts.item("Album", recording.album.as_str());
    }
    if let Some(ms) = recording.duration_ms {
        facts = facts.item("Length", mono(clock(ms)));
    }
    facts = facts.item("In the library", if here { "Yes" } else { "No" });
    let actions = if here {
        nodes![
            ui::button("Play")
                .key("play")
                .variant("primary")
                .size("sm")
                .icon("play")
                .keys(["enter"])
                .on_click(Msg::Play),
        ]
    } else {
        Vec::new()
    };
    let url = format!("https://musicbrainz.org/recording/{}", recording.id);
    details(
        &recording.title,
        or(&recording.artist, "Unknown artist"),
        actions,
        facts,
    )
    .child(ui::text(ui::span(url.as_str()).href(url)).key("recording"))
}
