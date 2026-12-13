//! `clio review`: the TSP surface that walks the import review queue.
//!
//! A head row, the item's candidates (and an as-is row) beside a detail card, and below them the
//! incoming files in three views: pairing, destination and tag changes. Apply, As-is and Skip take
//! effect at once, show what they are doing while they run, and offer Undo in a toast; undoing an
//! apply reopens the item and puts the surface back on it.
//!
//! The model ([`App`], [`Screen`], [`Queue`]) holds no I/O: it draws and answers keys. [`Runner`]
//! owns the session and the blocking work (store, files, network, daemon) and renders a busy
//! frame before each blocking call.

use crate::config::{Config, ImportMode};
use crate::daemon::{
    DaemonEvent, DaemonRequest, DaemonResponse, PlaybackStatusKind, SpawnContext, send_request,
    subscribe_events, unix_now_ms,
};
use crate::import::{
    ImportError, ImportPlan, ImportedReleaseSummary, IncomingTags, PlannedDest, ReviewItemPayload,
    TagChangeSummary, add_review_mbid_candidate, apply_review_as_is, apply_review_candidate,
    load_review_payload, merge_attrs, plan_as_is_import, plan_candidate_import, reopen_review_item,
    skip_review_item,
};
use crate::matcher::{IncomingFileSummary, MatchCandidate};
use crate::model::ReleaseDetail;
use crate::ops::{AttrEdit, OpsError, apply_undo};
use crate::provider::CachedHttpClient;
use crate::store::{ReviewRow, Store};
use crate::tags::TagFieldDiff;
use crate::ui::{confidence_tone, format_duration, mono_span, truncate_middle};
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tern_sdk::keys::Key;
use tern_sdk::ui::{
    self, BadgeSpec, Bound, ButtonSize, Column, Extent, Fx, Node, OverlaySize, TableRow, TextAlign,
    TextCell, Tone, View,
};
use tern_sdk::{Font, Input, Options, Session, Surface, SurfaceOptions, spans};

/// Panes narrower than this many columns (a phone) stack the layout and draw no key hints.
const NARROW_COLS: u32 = 96;

/// Where the prompt's input sits in the tree, for `Session::focus`.
const PROMPT_INPUT_ID: &str = "dock.prompt_card.prompt_input";

/// How long past a file's length a preview is assumed over. The daemon says nothing when a
/// preview ends by itself, so the surface times it out.
const PREVIEW_SLACK: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------
// Messages and small enums
// ---------------------------------------------------------------------------

/// What the user is looking at in the options table: a candidate release, or importing as-is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Choice {
    Candidate(usize),
    AsIs,
}

impl Choice {
    fn row_id(self) -> String {
        match self {
            Self::Candidate(i) => format!("c{i}"),
            Self::AsIs => "asis".to_string(),
        }
    }

    /// A row id that names no row parses to an index no list reaches, which the screen resolves
    /// to its default choice.
    fn from_row_id(id: &str) -> Self {
        if id == "asis" {
            return Self::AsIs;
        }
        Self::Candidate(
            id.strip_prefix('c')
                .and_then(|n| n.parse().ok())
                .unwrap_or(usize::MAX),
        )
    }
}

/// The views of the incoming files under the candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileView {
    Pairing,
    Destination,
    Tags,
}

impl FileView {
    const ALL: [Self; 3] = [Self::Pairing, Self::Destination, Self::Tags];

    const fn id(self) -> &'static str {
        match self {
            Self::Pairing => "pairing",
            Self::Destination => "destination",
            Self::Tags => "tags",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.id() == id)
    }

    fn step(self, delta: i32) -> Self {
        let at = Self::ALL.iter().position(|v| *v == self).unwrap_or(0) as i32;
        let n = Self::ALL.len() as i32;
        Self::ALL[(at + delta).rem_euclid(n) as usize]
    }
}

#[derive(Clone, Debug)]
pub enum ReviewMsg {
    /// A click on an option row.
    Choose(Choice),
    /// A double click on an option row: apply it.
    Activate(Choice),
    /// Move the option selection.
    MoveChoice(i32),
    /// The primary action of the selection: apply the candidate, or import as-is.
    Apply,
    AsIs,
    Skip,
    Next,
    Undo,
    SelectFile(usize),
    MoveFile(i32),
    PreviewFile(usize),
    TogglePreview,
    View(FileView),
    StepView(i32),
    RetryPlan,
    OpenMbid,
    OpenAttr,
    PromptSubmit,
    PromptCancel,
    PromptClear,
    FocusPrompt,
    ToggleKeys,
    ResumePending,
    Quit,
}

// ---------------------------------------------------------------------------
// Prompt
// ---------------------------------------------------------------------------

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

    /// Edits the text for `key`; `false` when the key is not an editing key.
    fn edit(&mut self, key: &Key) -> bool {
        match key.name.as_str() {
            "backspace" => self.backspace(),
            "delete" => self.delete(),
            "left" => self.cursor = self.cursor.saturating_sub(1),
            "right" => self.cursor = (self.cursor + 1).min(self.text.chars().count()),
            "home" => self.cursor = 0,
            "end" => self.cursor = self.text.chars().count(),
            "paste" => self.insert(key.text.as_deref().unwrap_or_default()),
            _ => match key.typed() {
                Some(t) => self.insert(t),
                None => return false,
            },
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Queue
// ---------------------------------------------------------------------------

struct QueueItem {
    id: i64,
    source_dir: String,
    /// Attributes the user added to this item in this session (starting from the `-s` flags).
    attrs: Vec<(String, String)>,
    /// Why the item can't be reviewed (its payload failed to load); it is skipped over.
    problem: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Imported { batch_id: i64 },
    Skipped,
}

impl Outcome {
    const fn undo_label(&self) -> &'static str {
        match self {
            Self::Imported { .. } => "Undo import",
            Self::Skipped => "Undo skip",
        }
    }
}

/// An item the user settled in this session, which Undo can take back.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settled {
    index: usize,
    outcome: Outcome,
    /// What the item is called in messages: the release it became, or its folder.
    label: String,
}

struct Queue {
    items: Vec<QueueItem>,
    /// In the order settled; Undo pops the last.
    settled: Vec<Settled>,
    /// The item on screen; `None` when the walk is over.
    cursor: Option<usize>,
}

impl Queue {
    fn new(rows: Vec<ReviewRow>, base_attrs: &[(String, String)]) -> Self {
        let items = rows
            .into_iter()
            .map(|row| QueueItem {
                id: row.id,
                source_dir: row.source_dir,
                attrs: base_attrs.to_vec(),
                problem: None,
            })
            .collect();
        Self {
            items,
            settled: Vec::new(),
            cursor: None,
        }
    }

    fn is_open(&self, index: usize) -> bool {
        self.items[index].problem.is_none() && !self.settled.iter().any(|s| s.index == index)
    }

    /// The first open item after `after`, or from the start when `None`.
    fn next_open(&self, after: Option<usize>) -> Option<usize> {
        let start = after.map_or(0, |a| a + 1);
        (start..self.items.len()).find(|&i| self.is_open(i))
    }

    fn open_count(&self) -> usize {
        (0..self.items.len()).filter(|&i| self.is_open(i)).count()
    }

    fn count(&self, outcome: fn(&Outcome) -> bool) -> usize {
        self.settled.iter().filter(|s| outcome(&s.outcome)).count()
    }

    fn imported(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Imported { .. }))
    }

    fn skipped(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Skipped))
    }

    fn problems(&self) -> Vec<&QueueItem> {
        self.items.iter().filter(|i| i.problem.is_some()).collect()
    }
}

// ---------------------------------------------------------------------------
// Screen: one item
// ---------------------------------------------------------------------------

enum PlanSlot {
    Ready(ImportPlan),
    Failed(String),
}

struct Preview {
    file: usize,
    /// When the request went out, to tell the daemon's later events from earlier ones.
    started_ms: u64,
    /// When the file should have finished; `None` when its length is unknown.
    until: Option<Instant>,
}

struct Screen {
    id: i64,
    source_dir: String,
    reason: String,
    payload: ReviewItemPayload,
    choice: Choice,
    file_cursor: usize,
    view: FileView,
    /// Attributes added in this session, one value per key.
    attrs: Vec<(String, String)>,
    prompt: Option<PromptState>,
    /// The files' current tags, read when a candidate is first planned.
    tags: Option<IncomingTags>,
    plans: HashMap<Choice, PlanSlot>,
    previewing: Option<Preview>,
}

impl Screen {
    fn new(row: ReviewRow, payload: ReviewItemPayload, attrs: Vec<(String, String)>) -> Self {
        let mut screen = Self {
            id: row.id,
            source_dir: row.source_dir,
            reason: row.reason,
            payload,
            choice: Choice::AsIs,
            file_cursor: 0,
            view: FileView::Pairing,
            attrs,
            prompt: None,
            tags: None,
            plans: HashMap::new(),
            previewing: None,
        };
        screen.choice = screen.default_choice();
        screen
    }

    fn default_choice(&self) -> Choice {
        if self.payload.candidates.is_empty() {
            Choice::AsIs
        } else {
            Choice::Candidate(0)
        }
    }

    /// Resolves a choice that no longer names a row to the default one.
    fn choose(&mut self, choice: Choice) {
        self.choice = match choice {
            Choice::Candidate(i) if i < self.payload.candidates.len() => choice,
            Choice::Candidate(_) => self.default_choice(),
            Choice::AsIs => Choice::AsIs,
        };
    }

    /// Moves through the candidates and then the as-is row, stopping at both ends.
    fn move_choice(&mut self, delta: i32) {
        let last = self.payload.candidates.len();
        let at = match self.choice {
            Choice::Candidate(i) => i,
            Choice::AsIs => last,
        };
        let to = (at as i64 + i64::from(delta)).clamp(0, last as i64) as usize;
        self.choose(if to == last {
            Choice::AsIs
        } else {
            Choice::Candidate(to)
        });
    }

    fn move_file(&mut self, delta: i32) {
        let last = self.payload.group.files.len().saturating_sub(1);
        self.file_cursor =
            (self.file_cursor as i64 + i64::from(delta)).clamp(0, last as i64) as usize;
    }

    /// The selected candidate and its index; `None` for the as-is row.
    fn candidate(&self) -> Option<(usize, &MatchCandidate)> {
        match self.choice {
            Choice::Candidate(i) => self.payload.candidates.get(i).map(|c| (i, c)),
            Choice::AsIs => None,
        }
    }

    fn plan(&self) -> Option<&PlanSlot> {
        self.plans.get(&self.choice)
    }

    fn ready_plan(&self) -> Option<&ImportPlan> {
        match self.plan() {
            Some(PlanSlot::Ready(plan)) => Some(plan),
            _ => None,
        }
    }

    fn local_album(&self) -> String {
        self.payload
            .group
            .majority_album()
            .unwrap_or_else(|| "Untitled folder".to_string())
    }

    fn local_artist(&self) -> String {
        self.payload
            .group
            .majority_album_artist()
            .unwrap_or_else(|| "Unknown artist".to_string())
    }

    /// What the selection is called in messages.
    fn choice_title(&self) -> String {
        self.candidate()
            .map_or_else(|| self.local_album(), |(_, c)| c.release.title.clone())
    }

    fn add_attr(&mut self, key: String, value: String) {
        self.attrs = merge_attrs(&self.attrs, &[(key, value)]);
        self.plans.clear();
    }

    /// Every attribute the import will carry: the item's own, then this session's.
    fn all_attrs(&self) -> Vec<(String, String)> {
        merge_attrs(&self.payload.extra_attrs, &self.attrs)
    }

    fn file(&self, index: usize) -> Option<&IncomingFileSummary> {
        self.payload.group.files.get(index)
    }

    /// Ends the preview when the daemon reports playback stopped or another track started after
    /// it did; a pause is the preview itself taking over from a playing queue. Returns the
    /// daemon's message when it reports an error.
    fn on_daemon_event(&mut self, event: DaemonEvent) -> Option<String> {
        let started_ms = self.previewing.as_ref()?.started_ms;
        match event {
            DaemonEvent::State { snapshot }
                if snapshot.state != PlaybackStatusKind::Paused
                    && snapshot.anchor_unix_ms >= started_ms =>
            {
                self.previewing = None;
                None
            }
            DaemonEvent::Error { message } => {
                self.previewing = None;
                Some(message)
            }
            _ => None,
        }
    }

    /// The daemon says nothing when a preview plays to its end, so it is over once its file's
    /// length has passed.
    fn expire_preview(&mut self, now: Instant) {
        if self
            .previewing
            .as_ref()
            .and_then(|p| p.until)
            .is_some_and(|until| now >= until)
        {
            self.previewing = None;
        }
    }
}

// ---------------------------------------------------------------------------
// App: everything that is drawn
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BusyKind {
    Apply,
    AsIs,
    Skip,
    Mbid,
    Undo,
    Preview,
    Plan,
}

impl BusyKind {
    /// Work that writes to the library or the queue. Reading plans and starting a preview leave
    /// the buttons alone.
    const fn changes_state(self) -> bool {
        !matches!(self, Self::Preview | Self::Plan)
    }
}

struct Busy {
    kind: BusyKind,
    label: String,
}

struct Toast {
    seq: u64,
    tone: Tone,
    text: String,
    sub: Option<String>,
    undo: bool,
}

struct App {
    queue: Queue,
    screen: Option<Screen>,
    toast: Option<Toast>,
    toast_seq: u64,
    busy: Option<Busy>,
    keys_open: bool,
    narrow: bool,
}

impl App {
    fn new(rows: Vec<ReviewRow>, base_attrs: &[(String, String)]) -> Self {
        Self {
            queue: Queue::new(rows, base_attrs),
            screen: None,
            toast: None,
            toast_seq: 0,
            busy: None,
            keys_open: false,
            narrow: false,
        }
    }

    // ----- state changes -------------------------------------------------

    fn notify(&mut self, tone: Tone, text: impl Into<String>, sub: Option<String>, undo: bool) {
        self.toast_seq += 1;
        self.toast = Some(Toast {
            seq: self.toast_seq,
            tone,
            text: text.into(),
            sub: sub.map(|s| truncate_middle(s.lines().next().unwrap_or_default(), 110)),
            undo,
        });
    }

    fn fail(&mut self, what: &str, why: impl ToString) {
        self.notify(Tone::Error, what, Some(why.to_string()), false);
    }

    /// Takes the screen off, keeping the attributes the user added to its item.
    fn detach_screen(&mut self) -> Option<Screen> {
        let screen = self.screen.take()?;
        if let Some(index) = self.queue.cursor {
            self.queue.items[index].attrs.clone_from(&screen.attrs);
        }
        Some(screen)
    }

    /// Puts the surface on item `at`, or on the done state when `at` is `None`. An item that
    /// fails to load is marked as a problem and the first open item after it is tried instead.
    fn open(&mut self, store: &Store, mut at: Option<usize>) {
        self.detach_screen();
        while let Some(index) = at {
            self.queue.cursor = Some(index);
            let item = &self.queue.items[index];
            match load_screen(store, item) {
                Ok(screen) => {
                    self.screen = Some(screen);
                    return;
                }
                Err(why) => {
                    let label = format!("Couldn't load review #{}", item.id);
                    self.queue.items[index].problem = Some(why.clone());
                    self.notify(Tone::Error, label, Some(why), false);
                    at = self.queue.next_open(Some(index));
                }
            }
        }
        self.queue.cursor = None;
    }

    /// Records the current item as settled and moves on to the next open one.
    fn settle(&mut self, store: &Store, outcome: Outcome, label: String) {
        if let Some(index) = self.queue.cursor {
            self.queue.settled.push(Settled {
                index,
                outcome,
                label,
            });
        }
        self.advance(store);
    }

    /// Leaves the current item as it is and shows the next open one.
    fn advance(&mut self, store: &Store) {
        let next = self.queue.next_open(self.queue.cursor);
        self.open(store, next);
    }

    /// Takes back the last settled item: it is open again and the surface returns to it.
    fn unsettle(&mut self, store: &Store) -> Option<Settled> {
        let settled = self.queue.settled.pop()?;
        self.open(store, Some(settled.index));
        Some(settled)
    }

    // ----- keys ----------------------------------------------------------

    /// The message a key stands for, editing the prompt text in place when one is open.
    fn on_key(&mut self, key: &Key) -> Option<ReviewMsg> {
        use ReviewMsg::*;
        if key.is("ctrl+c") {
            return Some(Quit);
        }
        let asks_for_keys = key.typed() == Some("?");
        if self.keys_open {
            return (key.is("escape") || asks_for_keys).then_some(ToggleKeys);
        }
        if let Some(prompt) = self.screen.as_mut().and_then(|s| s.prompt.as_mut()) {
            if key.is("escape") {
                return Some(PromptCancel);
            }
            if key.is("enter") {
                return Some(PromptSubmit);
            }
            prompt.edit(key);
            return None;
        }
        if asks_for_keys {
            return Some(ToggleKeys);
        }
        if key.is("q") {
            return Some(Quit);
        }
        if key.is("z") || key.is("ctrl+z") {
            return Some(Undo);
        }
        if self.screen.is_none() {
            return key.is("enter").then_some(if self.queue.open_count() > 0 {
                ResumePending
            } else {
                Quit
            });
        }
        let msg = if key.is("j") || key.is("down") {
            MoveChoice(1)
        } else if key.is("k") || key.is("up") {
            MoveChoice(-1)
        } else if key.is("enter") || key.is("a") {
            Apply
        } else if key.is("u") {
            AsIs
        } else if key.is("p") || key.is("space") {
            TogglePreview
        } else if key.is("page_down") {
            MoveFile(1)
        } else if key.is("page_up") {
            MoveFile(-1)
        } else if key.is("home") {
            MoveFile(i32::MIN)
        } else if key.is("end") {
            MoveFile(i32::MAX)
        } else if key.is("tab") || key.is("]") {
            StepView(1)
        } else if key.is("shift+tab") || key.is("[") {
            StepView(-1)
        } else if key.is("m") {
            OpenMbid
        } else if key.is("s") {
            OpenAttr
        } else if key.is("n") {
            Next
        } else if key.is("x") {
            Skip
        } else {
            return None;
        };
        Some(msg)
    }

    // ----- drawing -------------------------------------------------------

    /// Keycaps and the legend show on a wide pane with nothing in front of the page.
    fn shows_keys(&self) -> bool {
        !self.narrow && !self.keys_open
    }

    fn prompt_open(&self) -> bool {
        self.screen.as_ref().is_some_and(|s| s.prompt.is_some())
    }

    /// A change to the library or the queue is running.
    fn changing(&self) -> bool {
        self.busy.as_ref().is_some_and(|b| b.kind.changes_state())
    }

    fn view(&self) -> View<ReviewMsg> {
        let mut main: Vec<Node<ReviewMsg>> = vec![self.head()];
        match &self.screen {
            Some(screen) => main.extend(self.item(screen)),
            None => main.extend(self.done()),
        }
        if let Some(toast) = &self.toast {
            main.push(toast_node(toast).into());
        }
        let mut view = View::new().main(ui::col().gap("md").children(main));
        if let Some(dock) = self.dock() {
            view = view.dock(dock);
        }
        if self.keys_open {
            view = view.layer(ui::col().child(self.key_sheet()));
        }
        view
    }

    fn head(&self) -> Node<ReviewMsg> {
        let meta = match (&self.screen, self.queue.cursor) {
            (Some(_), Some(index)) => format!("Item {} of {}", index + 1, self.queue.items.len()),
            _ => match self.queue.settled.len() {
                0 => String::new(),
                n => format!("{n} reviewed"),
            },
        };
        let title = ui::text(ui::span("Clio Review").style("title")).key("title");
        let meta = ui::text(ui::span(meta).style("muted")).key("meta");
        let reason = self.screen.as_ref().map(|s| {
            ui::badge(reason_label(&s.reason))
                .key("reason")
                .tone(Tone::Pending)
        });
        let quit = ui::button("Quit")
            .key("quit")
            .variant("quiet")
            .size(ButtonSize::Md)
            .title(self.hint("Quit", "Q"))
            .on_click(ReviewMsg::Quit);
        // The toast's Undo fades after a few seconds; this stays until the next item is settled.
        // (With the walk over, the done state has its own.)
        let undo = self
            .screen
            .as_ref()
            .and_then(|_| self.queue.settled.last())
            .map(|last| {
                let label = last.outcome.undo_label();
                self.action(BusyKind::Undo, label)
                    .key("undo")
                    .variant("quiet")
                    .icon("undo")
                    .title(self.hint(label, "Z"))
                    .on_click(ReviewMsg::Undo)
            });

        if self.narrow {
            let mut line = ui::row()
                .key("sub")
                .wrap(true)
                .gap("sm")
                .align("center")
                .child(meta);
            if let Some(reason) = reason {
                line = line.child(reason);
            }
            let mut buttons = ui::row().key("buttons").align("center").gap("xs");
            if let Some(undo) = undo {
                buttons = buttons.child(undo);
            }
            ui::col()
                .key("head")
                .gap("sm")
                .child(
                    ui::row()
                        .key("top")
                        .justify("between")
                        .align("center")
                        .child(title)
                        .child(buttons.child(quit)),
                )
                .child(line)
                .into()
        } else {
            let mut end = ui::row().key("head_end").align("center").gap("sm");
            if let Some(reason) = reason {
                end = end.child(reason);
            }
            if let Some(undo) = undo {
                end = end.child(undo);
            }
            ui::row()
                .key("head")
                .justify("between")
                .align("center")
                .child(
                    ui::row()
                        .key("title_group")
                        .align("baseline")
                        .gap("md")
                        .child(title)
                        .child(meta),
                )
                .child(end.child(quit))
                .into()
        }
    }

    // ----- the item ------------------------------------------------------

    fn item(&self, screen: &Screen) -> Vec<Node<ReviewMsg>> {
        vec![
            self.body(screen),
            self.files_bar(screen),
            self.files_view(screen),
        ]
    }

    fn body(&self, screen: &Screen) -> Node<ReviewMsg> {
        let options = self.options_table(screen);
        let card = self.detail_card(screen).key("detail");
        if self.narrow {
            ui::col()
                .key("body")
                .gap("md")
                .child(options)
                .child(card)
                .into()
        } else {
            ui::row()
                .key("body")
                .align("stretch")
                .gap("lg")
                .child(
                    ui::col()
                        .key("left")
                        .gap("sm")
                        .grow(1.0)
                        .basis(0.0)
                        .child(options),
                )
                .child(
                    card.min(Bound::w(Extent::Ch(44.0)))
                        .max(Bound::w(Extent::Ch(56.0))),
                )
                .into()
        }
    }

    fn options_table(&self, screen: &Screen) -> ui::Table<ReviewMsg> {
        let mut table = ui::table()
            .key("candidates")
            .selectable(true)
            .selected(screen.choice.row_id())
            .col(
                Column::new("idx", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(Column::new("release", "Release").grow(1.0).priority(9.0))
            .col(Column::new("score", "Match").priority(8.0))
            .col(
                Column::new("year", "Year")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(6.0),
            )
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            )
            .col(Column::new("artist", "Artist").grow(0.5).priority(4.0))
            .on_select(|id| ReviewMsg::Choose(Choice::from_row_id(id)))
            .on_activate(|id| ReviewMsg::Activate(Choice::from_row_id(id)));

        for (idx, cand) in screen.payload.candidates.iter().enumerate() {
            let tone = confidence_tone(cand.score);
            table = table.row(
                TableRow::new(Choice::Candidate(idx).row_id())
                    .cell("idx", (idx + 1).to_string())
                    .cell(
                        "release",
                        TextCell::new(cand.release.title.clone()).dot(tone.clone()),
                    )
                    .cell(
                        "score",
                        BadgeSpec::new(format!("{:.0}%", cand.score * 100.0)).tone(tone),
                    )
                    .cell("year", year_text(cand.release.year))
                    .cell("tracks", cand.release.tracks.len().to_string())
                    .cell(
                        "artist",
                        TextCell::new(truncate_end(&cand.release.album_artist, 28))
                            .title(cand.release.album_artist.clone()),
                    ),
            );
        }
        let local_artist = screen.local_artist();
        table.row(
            TableRow::new(Choice::AsIs.row_id())
                .cell("idx", ui::span("–").style("muted"))
                .cell(
                    "release",
                    TextCell::new("As-is: keep current tags").dot(Tone::Muted),
                )
                .cell(
                    "year",
                    year_text(screen.payload.group.files.iter().find_map(|f| f.year)),
                )
                .cell("tracks", screen.payload.group.files.len().to_string())
                .cell(
                    "artist",
                    TextCell::new(truncate_end(&local_artist, 28)).title(local_artist),
                ),
        )
    }

    /// A button of the detail card or prompt: busy while its own work runs, dimmed while another
    /// change runs.
    fn action(&self, kind: BusyKind, label: &str) -> ui::Button<ReviewMsg> {
        let button = ui::button(label).size(ButtonSize::Md);
        match &self.busy {
            Some(busy) if busy.kind == kind => button.busy(true),
            Some(busy) if busy.kind.changes_state() => button.disabled(true),
            _ => button,
        }
    }

    /// Hover text naming a button's key, on a wide pane only.
    fn hint(&self, label: &str, key: &str) -> String {
        if self.narrow {
            String::new()
        } else {
            format!("{label} ({key})")
        }
    }

    fn detail_card(&self, screen: &Screen) -> ui::Card<ReviewMsg> {
        let attrs = screen.all_attrs();
        let attrs_text = if attrs.is_empty() {
            "none".to_string()
        } else {
            attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let plan = screen.plan();
        let folder: ui::Span = match plan {
            Some(PlanSlot::Ready(plan)) => match plan.dest_dir() {
                Some("") => ui::span("library root").style("muted"),
                Some(dir) => ui::span(truncate_middle(dir, 48)).style("path"),
                None => ui::span("nothing is imported").style("muted"),
            },
            Some(PlanSlot::Failed(_)) => ui::span("unknown").style("muted"),
            None => ui::span("Working out destinations…")
                .style("muted")
                .fx(Fx::Shimmer),
        };
        let replaced = screen.ready_plan().map_or(0, |plan| {
            plan.files
                .iter()
                .filter(|f| f.dest.as_ref().is_some_and(|d| d.replaces))
                .count()
        });
        let mode = screen.payload.mode;

        let mut kv = ui::kv().key("kv");
        let (head, meta) = match screen.candidate() {
            Some((i, cand)) => {
                let mut matched = format!(
                    "{:.0}% · {} paired",
                    cand.score * 100.0,
                    cand.mappings.len()
                );
                if cand.unmatched_incoming > 0 {
                    matched.push_str(&format!(" · {} unmatched", cand.unmatched_incoming));
                }
                if cand.missing_catalog > 0 {
                    matched.push_str(&format!(" · {} missing", cand.missing_catalog));
                }
                kv = kv
                    .item("Artist", cand.release.album_artist.clone())
                    .item("Year", mono_span(year_text(cand.release.year)))
                    .item("Match", mono_span(matched))
                    .item("MBID", mono_span(cand.release.mb_release_id.clone()));
                if let Some(label) = &cand.release.label {
                    kv = kv.item("Label", label.clone());
                }
                if !cand.reasons.is_empty() {
                    kv = kv.item("Notes", cand.reasons.join("; "));
                }
                (
                    cand.release.title.clone(),
                    format!("Candidate {} of {}", i + 1, screen.payload.candidates.len()),
                )
            }
            None => {
                kv = kv.item("Artist", screen.local_artist()).item(
                    "Files",
                    mono_span(screen.payload.group.files.len().to_string()),
                );
                let meta = if screen.payload.candidates.is_empty() {
                    "No MusicBrainz match".to_string()
                } else {
                    "Keeps each file's tags".to_string()
                };
                (screen.local_album(), meta)
            }
        };
        kv = kv.item("Folder", folder).item("Mode", mode_label(mode));
        if replaced > 0 {
            kv = kv.item(
                "Replaces",
                ui::span(plural(replaced, "existing file", "existing files")).style("warning"),
            );
        }
        kv = kv.item("Attrs", mono_span(attrs_text));

        let (primary_kind, primary_label, primary_hint) = match screen.choice {
            Choice::Candidate(_) => (BusyKind::Apply, "Apply", "Apply"),
            Choice::AsIs => (BusyKind::AsIs, "Import as-is", "Import as-is"),
        };
        let mut primary = self
            .action(primary_kind, primary_label)
            .variant(if self.prompt_open() {
                "default"
            } else {
                "primary"
            })
            .on_click(ReviewMsg::Apply);
        if self.shows_keys() && !self.prompt_open() && !self.changing() {
            primary = primary.keys(["enter"]);
        } else {
            primary = primary.title(self.hint(primary_hint, "Enter"));
        }

        let mut actions = ui::row().key("actions").wrap(true).gap("sm");
        if matches!(screen.choice, Choice::Candidate(_)) {
            actions = actions.child(
                self.action(BusyKind::AsIs, "Import as-is")
                    .key("as_is")
                    .title(self.hint("Import as-is", "U"))
                    .on_click(ReviewMsg::AsIs),
            );
        }
        actions = actions
            .child(
                self.action(BusyKind::Mbid, "Add MBID…")
                    .key("mbid")
                    .title(self.hint("Add a MusicBrainz release by ID", "M"))
                    .on_click(ReviewMsg::OpenMbid),
            )
            .child(
                ui::button("Set attribute…")
                    .key("attr")
                    .size(ButtonSize::Md)
                    .disabled(self.changing())
                    .title(self.hint("Set a release attribute", "S"))
                    .on_click(ReviewMsg::OpenAttr),
            )
            .child(
                ui::button("Next")
                    .key("next")
                    .variant("quiet")
                    .size(ButtonSize::Md)
                    .disabled(self.changing())
                    .title(self.hint("Leave it pending and go on", "N"))
                    .on_click(ReviewMsg::Next),
            )
            .child(
                self.action(BusyKind::Skip, "Skip")
                    .key("skip")
                    .title(self.hint("Skip this item", "X"))
                    .on_click(ReviewMsg::Skip),
            );

        ui::card()
            .head(head)
            .meta(meta)
            .end(primary.key("apply"))
            .child(kv)
            .child(actions)
    }

    // ----- the files -----------------------------------------------------

    fn files_bar(&self, screen: &Screen) -> Node<ReviewMsg> {
        let files = screen.payload.group.files.len();
        let note = ui::text(
            ui::span(format!(
                "{} in {}",
                plural(files, "incoming file", "incoming files"),
                screen.source_dir
            ))
            .style("muted"),
        )
        .key("note")
        .truncate("middle")
        .title(screen.source_dir.clone());

        let previewing = screen.previewing.is_some();
        let preview = self
            .action(
                BusyKind::Preview,
                if previewing {
                    "Stop preview"
                } else {
                    "Preview"
                },
            )
            .key("preview")
            .icon(if previewing { "stop" } else { "play" })
            .title(self.hint(
                if previewing {
                    "Stop the preview"
                } else {
                    "Play the selected file"
                },
                "P",
            ))
            .on_click(ReviewMsg::TogglePreview);

        let controls = ui::row()
            .key("controls")
            .wrap(true)
            .align("center")
            .gap("sm")
            .shrink(0.0)
            .child(self.view_tabs(screen))
            .child(preview);
        if self.narrow {
            ui::col()
                .key("files_bar")
                .gap("sm")
                .child(note)
                .child(controls)
                .into()
        } else {
            ui::row()
                .key("files_bar")
                .justify("between")
                .align("center")
                .gap("md")
                .child(note.grow(1.0).shrink(1.0))
                .child(controls)
                .into()
        }
    }

    fn view_tabs(&self, screen: &Screen) -> ui::Tabs<ReviewMsg> {
        let muted = |n: usize| ui::span(format!(" {n}")).style("muted");
        let pairing = if screen.candidate().is_some() {
            "Pairing"
        } else {
            "Files"
        };
        let changes = screen.ready_plan().map(|plan| {
            let summary = plan.tag_change_summary();
            summary.shared.len() + summary.per_file.iter().map(|(_, c)| c.len()).sum::<usize>()
        });
        let tags = match changes {
            Some(n) if n > 0 => spans!["Tag changes", muted(n)],
            _ => spans!["Tag changes"],
        };
        ui::tabs()
            .key("views")
            .variant("segmented")
            .active(screen.view.id())
            .tab(FileView::Pairing.id(), pairing)
            .tab(FileView::Destination.id(), "Destination")
            .tab(FileView::Tags.id(), tags)
            .on_select(|id| ReviewMsg::View(FileView::from_id(id).unwrap_or(FileView::Pairing)))
    }

    fn files_view(&self, screen: &Screen) -> Node<ReviewMsg> {
        match screen.view {
            FileView::Pairing => match screen.candidate() {
                Some((_, cand)) => self.pairing_table(screen, cand).into(),
                None => self.incoming_table(screen).into(),
            },
            FileView::Destination => match screen.plan() {
                Some(PlanSlot::Ready(plan)) => self.destination_table(screen, plan).into(),
                Some(PlanSlot::Failed(why)) => self.plan_error(why).into(),
                None => ui::skeleton()
                    .key("files_dest")
                    .shape("rows")
                    .rows(5u32)
                    .into(),
            },
            FileView::Tags => match screen.plan() {
                Some(PlanSlot::Ready(plan)) if self.narrow => self.tags_list(screen, plan).into(),
                Some(PlanSlot::Ready(plan)) => self.tags_table(screen, plan).into(),
                Some(PlanSlot::Failed(why)) => self.plan_error(why).into(),
                None => ui::skeleton()
                    .key("files_tags")
                    .shape("rows")
                    .rows(5u32)
                    .into(),
            },
        }
    }

    fn plan_error(&self, why: &str) -> ui::Card<ReviewMsg> {
        ui::card()
            .key("plan_error")
            .tone(Tone::Error)
            .icon("warn")
            .head("Couldn't work out where the files go")
            .end(
                self.action(BusyKind::Plan, "Retry")
                    .icon("repeat")
                    .on_click(ReviewMsg::RetryPlan),
            )
            .child(ui::code(why.to_string()))
    }

    /// A table of the group's files whose rows select the file cursor and preview on activation.
    fn file_table(&self, key: &str) -> ui::Table<ReviewMsg> {
        ui::table()
            .key(key.to_string())
            .selectable(true)
            .on_select(|id| ReviewMsg::SelectFile(file_index(id)))
            .on_activate(|id| ReviewMsg::PreviewFile(file_index(id)))
            .on_action_with("preview", |a| {
                ReviewMsg::PreviewFile(a.item.as_deref().map_or(usize::MAX, file_index))
            })
    }

    fn file_row(&self, index: usize) -> TableRow {
        TableRow::new(format!("f{index}")).menu("preview")
    }

    /// The file's label cell: marked while it is the file being previewed.
    fn name_cell(&self, screen: &Screen, index: usize, label: String) -> TextCell {
        let cell = TextCell::new(label);
        match &screen.previewing {
            Some(p) if p.file == index => cell.icon("play").tone(Tone::Accent),
            _ => cell,
        }
    }

    fn pairing_table(&self, screen: &Screen, cand: &MatchCandidate) -> ui::Table<ReviewMsg> {
        let map_by_inc: HashMap<usize, _> = cand
            .mappings
            .iter()
            .map(|m| (m.incoming_index, m))
            .collect();
        let mut table = self
            .file_table("files_pairing")
            .selected(format!("f{}", screen.file_cursor))
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("local", "Incoming file")
                    .grow(1.0)
                    .priority(9.0),
            )
            .col(Column::new("matched", "Candidate track").priority(6.0))
            .col(Column::new("fit", "Fit").priority(8.0))
            .col(
                Column::new("delta", "Δ length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            );
        for (idx, file) in screen.payload.group.files.iter().enumerate() {
            let (matched, delta, fit) = match map_by_inc.get(&idx) {
                Some(m) => {
                    let track = cand.release.tracks.get(m.catalog_index).map_or_else(
                        || "?".to_string(),
                        |t| format!("{:02} {}", t.track_number, t.title),
                    );
                    let delta = m.duration_delta_ms.map_or_else(
                        || "–".to_string(),
                        |ms| format!("±{:.1}s", ms as f64 / 1000.0),
                    );
                    let fit = BadgeSpec::new(format!("{:.0}%", m.title_similarity * 100.0))
                        .tone(confidence_tone(m.title_similarity));
                    (track, delta, fit)
                }
                None => (
                    "not in this release".to_string(),
                    format_duration(file.length_ms),
                    BadgeSpec::new("no match").tone(Tone::Error),
                ),
            };
            table = table.row(
                self.file_row(idx)
                    .cell("num", format!("{:02}", idx + 1))
                    .cell("local", self.name_cell(screen, idx, file_label(file)))
                    .cell("matched", matched)
                    .cell("fit", fit)
                    .cell("delta", delta),
            );
        }
        table
    }

    fn incoming_table(&self, screen: &Screen) -> ui::Table<ReviewMsg> {
        let mut table = self
            .file_table("files_incoming")
            .selected(format!("f{}", screen.file_cursor))
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(Column::new("title", "Title").grow(1.0).priority(9.0))
            .col(Column::new("artist", "Artist").grow(0.5).priority(6.0))
            .col(
                Column::new("len", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (idx, file) in screen.payload.group.files.iter().enumerate() {
            let title = file.title.clone().unwrap_or_else(|| file.file_name.clone());
            table = table.row(
                self.file_row(idx)
                    .cell("num", format!("{:02}", idx + 1))
                    .cell("title", self.name_cell(screen, idx, title))
                    .cell("artist", file.artist.clone().unwrap_or_else(|| "?".into()))
                    .cell("len", format_duration(file.length_ms)),
            );
        }
        table
    }

    fn destination_table(&self, screen: &Screen, plan: &ImportPlan) -> ui::Table<ReviewMsg> {
        let mut table = self
            .file_table("files_dest")
            .selected(format!("f{}", screen.file_cursor))
            .empty("Nothing to place.")
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("file", "Incoming file")
                    .priority(5.0)
                    .truncate("middle"),
            )
            .col(
                Column::new("dest", "Destination in the library")
                    .grow(1.0)
                    .priority(9.0)
                    .truncate("middle"),
            )
            .col(Column::new("state", "").priority(7.0));
        for (idx, (file, planned)) in screen
            .payload
            .group
            .files
            .iter()
            .zip(&plan.files)
            .enumerate()
        {
            let row = self
                .file_row(idx)
                .cell("num", format!("{:02}", idx + 1))
                .cell("file", self.name_cell(screen, idx, file.file_name.clone()));
            let row = match &planned.dest {
                Some(PlannedDest { rel_path, replaces }) => {
                    let row = row.cell("dest", rel_path.clone()).title(rel_path.clone());
                    if *replaces {
                        row.cell("state", TextCell::new("Replaces a file").dot(Tone::Warning))
                    } else {
                        row
                    }
                }
                None => row.cell(
                    "dest",
                    ui::span("Stays in the incoming folder").style("muted"),
                ),
            };
            table = table.row(row);
        }
        table
    }

    fn tag_empty_text(screen: &Screen) -> &'static str {
        if screen.candidate().is_none() {
            "As-is keeps every file's tags as they are."
        } else {
            "No tag changes: these files already carry this release's tags."
        }
    }

    /// The tag changes as one table: what applies to which files, the field, and its value now
    /// and after the import.
    fn tags_table(&self, screen: &Screen, plan: &ImportPlan) -> ui::Table<ReviewMsg> {
        let summary = plan.tag_change_summary();
        let mut table = ui::table()
            .key("files_tags")
            .empty(Self::tag_empty_text(screen))
            .col(
                Column::new("scope", "Applies to")
                    .priority(4.0)
                    .truncate("middle"),
            )
            .col(Column::new("field", "Field").priority(8.0))
            .col(Column::new("before", "Now").grow(1.0).priority(7.0))
            .col(Column::new("after", "After import").grow(1.0).priority(9.0));
        for (n, (scope, lines)) in tag_groups(screen, plan, &summary).iter().enumerate() {
            for (i, line) in lines.iter().enumerate() {
                let scope_cell = if i == 0 {
                    ui::span(scope.clone()).style("muted")
                } else {
                    ui::span("")
                };
                let (before, after) = line.before_after();
                table = table.row(
                    TableRow::new(format!("g{n}.{i}"))
                        .cell("scope", scope_cell)
                        .cell("field", line.field())
                        .cell("before", before)
                        .cell("after", after),
                );
            }
        }
        table
    }

    /// The same changes for a narrow pane, where columns would hide: a heading per group over a
    /// list of fields whose values wrap, the old one struck and the new one marked.
    fn tags_list(&self, screen: &Screen, plan: &ImportPlan) -> ui::Col<ReviewMsg> {
        let summary = plan.tag_change_summary();
        let groups = tag_groups(screen, plan, &summary);
        let mut col = ui::col().key("files_tags").gap("sm");
        if groups.is_empty() {
            return col.child(ui::text(
                ui::span(Self::tag_empty_text(screen)).style("muted"),
            ));
        }
        for (n, (scope, lines)) in groups.iter().enumerate() {
            let mut kv = ui::kv().key(format!("kv{n}"));
            for line in lines {
                kv = kv.item(line.field(), line.change());
            }
            col = col
                .child(ui::text(ui::span(scope.clone()).style("strong")).key(format!("h{n}")))
                .child(kv);
        }
        col
    }

    // ----- dock, legend, prompt -------------------------------------------

    fn dock(&self) -> Option<Node<ReviewMsg>> {
        let mut children: Vec<Node<ReviewMsg>> = Vec::new();
        if let Some(prompt) = self.screen.as_ref().and_then(|s| s.prompt.as_ref()) {
            children.push(self.prompt_strip(prompt).into());
        }
        // Reading plans shows in place (a shimmer where the folder goes, skeleton rows below);
        // every other kind of work gets the spinner here, where it stays in sight on a scroll.
        if let Some(busy) = self.busy.as_ref().filter(|b| b.kind != BusyKind::Plan) {
            children.push(
                ui::spinner()
                    .key("busy")
                    .label(ui::span(busy.label.clone()).style("muted"))
                    .into(),
            );
        }
        if let Some(legend) = self.legend() {
            children.push(legend.into());
        }
        (!children.is_empty()).then(|| ui::col().gap("sm").children(children).into())
    }

    /// The page-level keys that have no button; every other binding is in the key sheet.
    fn legend(&self) -> Option<ui::TextNode<ReviewMsg>> {
        if !self.shows_keys() || self.prompt_open() {
            return None;
        }
        // The page-level keys that have no button, and only those that do something now.
        let mut entries: Vec<(&str, &str)> = Vec::new();
        if let Some(screen) = &self.screen {
            if !screen.payload.candidates.is_empty() {
                entries.push(("↑↓", "candidates"));
            }
            entries.push(("⇥", "views"));
        }
        entries.push(("?", "keys"));
        let mut line: Vec<ui::Span> = Vec::new();
        for (i, (key, what)) in entries.into_iter().enumerate() {
            if i > 0 {
                line.push(ui::span(" · ").style("muted"));
            }
            line.push(ui::span(key).style("key"));
            line.push(ui::span(format!(" {what}")).style("muted"));
        }
        Some(ui::text(line).key("legend"))
    }

    fn prompt_strip(&self, prompt: &PromptState) -> ui::Card<ReviewMsg> {
        let (head, placeholder, confirm) = match prompt.kind {
            PromptKind::Mbid => (
                "Add a MusicBrainz release",
                "Paste a release ID (e.g. 5a8b6d54-…)",
                "Look up",
            ),
            PromptKind::Attr => (
                "Set a release attribute",
                "key=value (e.g. soundtrack=game)",
                "Add",
            ),
        };
        let confirm_kind = match prompt.kind {
            PromptKind::Mbid => BusyKind::Mbid,
            PromptKind::Attr => BusyKind::Apply,
        };
        let mut ok = if matches!(prompt.kind, PromptKind::Mbid) {
            self.action(confirm_kind, confirm)
        } else {
            ui::button(confirm).size(ButtonSize::Md)
        }
        .key("ok")
        .variant("primary")
        .on_click(ReviewMsg::PromptSubmit);
        if !self.narrow {
            ok = ok.keys(["enter"]);
        }
        ui::card()
            .key("prompt_card")
            .tone(Tone::Accent)
            .head(head)
            .end(
                ui::row()
                    .gap("sm")
                    .child(
                        ui::button("Cancel")
                            .key("cancel")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .title(self.hint("Cancel", "Esc"))
                            .on_click(ReviewMsg::PromptCancel),
                    )
                    .child(ok),
            )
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

    fn key_sheet(&self) -> ui::Overlay<ReviewMsg> {
        const GROUPS: [(&str, &[(&str, &str)]); 4] = [
            (
                "Candidates",
                &[
                    ("↑↓", "Select a candidate"),
                    ("⏎", "Apply the selection"),
                    ("U", "Import as-is"),
                    ("M", "Add a MusicBrainz ID"),
                    ("S", "Set an attribute"),
                ],
            ),
            (
                "Item",
                &[
                    ("N", "Next, leave it pending"),
                    ("X", "Skip"),
                    ("Z", "Undo the last import or skip"),
                ],
            ),
            (
                "Files",
                &[
                    ("⇥", "Switch view"),
                    ("PgUp PgDn", "Select a file"),
                    ("P", "Preview the selected file"),
                ],
            ),
            (
                "Anywhere",
                &[
                    ("?", "Show or hide this list"),
                    ("Esc", "Close it"),
                    ("Q", "Quit"),
                ],
            ),
        ];
        // One list, so the keys share a column; a group's name sits in the description column.
        let mut kv = ui::kv().key("bindings");
        for (name, rows) in GROUPS {
            kv = kv.item("", ui::span(name).style("strong"));
            for (k, what) in rows {
                kv = kv.item(ui::span(*k).style("key"), *what);
            }
        }
        ui::overlay()
            .key("keys")
            .head("Keyboard shortcuts")
            .size(OverlaySize::Sm)
            .modal(true)
            .prop("actions", serde_json::json!({ "outside": "close" }))
            .on_action("close", ReviewMsg::ToggleKeys)
            .end(
                ui::button("Close")
                    .variant("quiet")
                    .size(ButtonSize::Md)
                    .on_click(ReviewMsg::ToggleKeys),
            )
            .child(kv)
    }

    // ----- the walk is over ------------------------------------------------

    fn done(&self) -> Vec<Node<ReviewMsg>> {
        let open = self.queue.open_count();
        let imported = self.queue.imported();
        let skipped = self.queue.skipped();
        let mut parts: Vec<String> = Vec::new();
        if imported > 0 {
            parts.push(format!("{imported} imported"));
        }
        if skipped > 0 {
            parts.push(format!("{skipped} skipped"));
        }
        if open > 0 {
            parts.push(format!("{open} left pending"));
        }

        let (icon, title, text) = if self.queue.items.is_empty() {
            (
                "inbox",
                "Nothing to review",
                "Releases that `clio import` isn't sure about wait here.".to_string(),
            )
        } else if open > 0 {
            ("history", "End of the queue", parts.join(" · "))
        } else {
            ("check", "All caught up", parts.join(" · "))
        };

        let mut actions = ui::row()
            .key("actions")
            .wrap(true)
            .gap("sm")
            .align("center");
        if open > 0 {
            let mut resume = ui::button(format!("Review {open} left pending"))
                .key("resume")
                .variant("primary")
                .size(ButtonSize::Md)
                .on_click(ReviewMsg::ResumePending);
            if self.shows_keys() {
                resume = resume.keys(["enter"]);
            }
            actions = actions.child(resume);
        }
        if let Some(last) = self.queue.settled.last() {
            let label = last.outcome.undo_label();
            actions = actions.child(
                self.action(BusyKind::Undo, label)
                    .key("undo")
                    .title(self.hint(label, "Z"))
                    .on_click(ReviewMsg::Undo),
            );
        }
        // The head's Quit is always there; with nothing left to review it is also the way on.
        if open == 0 {
            let mut quit = ui::button("Quit")
                .key("quit_done")
                .variant("primary")
                .size(ButtonSize::Md)
                .on_click(ReviewMsg::Quit);
            if self.shows_keys() {
                quit = quit.keys(["enter"]);
            }
            actions = actions.child(quit);
        }

        let mut nodes: Vec<Node<ReviewMsg>> = Vec::new();
        let problems = self.queue.problems();
        if !problems.is_empty() {
            let lines: Vec<String> = problems
                .iter()
                .map(|i| {
                    format!(
                        "#{} {}\n  {}",
                        i.id,
                        i.source_dir,
                        i.problem.as_deref().unwrap_or_default()
                    )
                })
                .collect();
            nodes.push(
                ui::card()
                    .key("problems")
                    .tone(Tone::Error)
                    .icon("warn")
                    .head(format!(
                        "Couldn't load {}",
                        plural(problems.len(), "review item", "review items")
                    ))
                    .meta("they stay in the queue; `clio review --skip <id>` clears one")
                    .child(ui::code(lines.join("\n")))
                    .into(),
            );
        }
        nodes.push(
            ui::empty(title)
                .key("done")
                .icon(icon)
                .text(text)
                .child(actions)
                .into(),
        );
        nodes
    }
}

fn load_screen(store: &Store, item: &QueueItem) -> Result<Screen, String> {
    let (row, payload) = load_review_payload(store, item.id).map_err(|e| e.to_string())?;
    if row.status != "pending" {
        return Err(format!("it is no longer pending (status: {})", row.status));
    }
    Ok(Screen::new(row, payload, item.attrs.clone()))
}

fn toast_node(toast: &Toast) -> ui::Toast<ReviewMsg> {
    let mut node = ui::toast(toast.text.clone())
        .key(format!("toast{}", toast.seq))
        .tone(toast.tone.clone());
    if let Some(sub) = &toast.sub {
        node = node.sub(sub.clone());
    }
    if toast.undo {
        node = node
            .prop("action", "undo")
            .prop("label", "Undo")
            .on_action("undo", ReviewMsg::Undo);
    }
    node
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

fn reason_label(reason: &str) -> String {
    reason.replace('_', " ")
}

fn mode_label(mode: ImportMode) -> &'static str {
    match mode {
        ImportMode::Reflink => "Reflink copy",
        ImportMode::Copy => "Copy",
        ImportMode::Move => "Move",
        ImportMode::InPlace => "In place",
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn year_text(year: Option<i32>) -> String {
    year.map_or_else(|| "–".to_string(), |y| y.to_string())
}

/// `text` cut to `max` characters, with an ellipsis where it is cut.
fn truncate_end(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

fn file_label(file: &IncomingFileSummary) -> String {
    match (&file.artist, &file.title) {
        (Some(a), Some(t)) => format!("{a} — {t}"),
        (_, Some(t)) => t.clone(),
        _ => file.file_name.clone(),
    }
}

/// The index in a file table's row id (`f3`); one no list reaches when it doesn't parse.
fn file_index(id: &str) -> usize {
    id.strip_prefix('f')
        .and_then(|n| n.parse().ok())
        .unwrap_or(usize::MAX)
}

fn field_label(field: &str) -> String {
    match field {
        "title" => "Title",
        "artist" => "Artist",
        "album_artist" => "Album artist",
        "album" => "Album",
        "genre" => "Genre",
        "year" => "Year",
        "release_date" => "Release date",
        "original_year" => "Original year",
        "original_release_date" => "Original date",
        "track_number" => "Track",
        "track_total" => "Track total",
        "disc_number" => "Disc",
        "disc_total" => "Disc total",
        "work" => "Work",
        "movement" => "Movement",
        "movement_number" => "Movement no.",
        "composer" => "Composer",
        "original_composer" => "Original composer",
        "conductor" => "Conductor",
        "arranger" => "Arranger",
        "lyricist" => "Lyricist",
        "producer" => "Producer",
        "engineer" => "Engineer",
        "label" => "Label",
        "catalog_number" => "Catalog no.",
        "isrc" => "ISRC",
        other => other,
    }
    .to_string()
}

fn value_cell(value: Option<&str>) -> ui::Span {
    match value {
        Some(v) => ui::span(v.to_string()),
        None => ui::span("–").style("muted"),
    }
}

/// What applies to which files, in reading order: the changes every written file gets, then each
/// file's own, then the files whose tags couldn't be read.
fn tag_groups<'a>(
    screen: &Screen,
    plan: &'a ImportPlan,
    summary: &'a TagChangeSummary,
) -> Vec<(String, Vec<TagLine<'a>>)> {
    let file_name = |index: usize| screen.file(index).map_or_else(String::new, file_label);
    let mut groups: Vec<(String, Vec<TagLine<'a>>)> = Vec::new();
    if !summary.shared.is_empty() {
        groups.push((
            format!("All {} files", summary.shared_files),
            summary.shared.iter().map(TagLine::Change).collect(),
        ));
    }
    for (index, changes) in &summary.per_file {
        groups.push((
            file_name(*index),
            changes.iter().map(TagLine::Change).collect(),
        ));
    }
    for (index, planned) in plan.files.iter().enumerate() {
        if let Some(why) = &planned.unreadable {
            groups.push((file_name(index), vec![TagLine::Unreadable(why)]));
        }
    }
    groups
}

/// One line of the tag-change table.
enum TagLine<'a> {
    Change(&'a TagFieldDiff),
    /// The file's tags couldn't be read, so what would change is unknown.
    Unreadable(&'a str),
}

impl TagLine<'_> {
    fn field(&self) -> String {
        match self {
            Self::Change(change) => field_label(&change.field),
            Self::Unreadable(_) => "Tags".to_string(),
        }
    }

    /// The current and the written value, as the wide table's two cells.
    fn before_after(&self) -> (ui::Span, ui::Span) {
        match self {
            Self::Change(change) => (
                value_cell(change.before.as_deref()),
                value_cell(change.after.as_deref()),
            ),
            Self::Unreadable(why) => (
                ui::span((*why).to_string()).style("error"),
                ui::span("not rewritten").style("muted"),
            ),
        }
    }

    /// Both values in one cell, for a narrow table: the old one struck, the new one marked.
    fn change(&self) -> Vec<ui::Span> {
        match self {
            Self::Change(change) => {
                let new =
                    ui::span(change.after.clone().unwrap_or_else(|| "–".to_string())).style("ins");
                match &change.before {
                    Some(old) => vec![
                        ui::span(old.clone()).style("del"),
                        ui::span(" → ").style("muted"),
                        new,
                    ],
                    None => vec![new],
                }
            }
            Self::Unreadable(why) => vec![ui::span((*why).to_string()).style("error")],
        }
    }
}

// ---------------------------------------------------------------------------
// Runner: the session and the blocking work
// ---------------------------------------------------------------------------

/// What the runner needs beyond the app: the store, files, network and daemon.
struct Env<'a> {
    store: &'a mut Store,
    config: &'a Config,
    root: &'a Path,
    http: CachedHttpClient,
    rt: tokio::runtime::Runtime,
    socket_path: &'a Path,
    spawn_ctx: &'a SpawnContext,
    /// The library's releases for path planning; dropped whenever the library changes.
    library: Option<Vec<ReleaseDetail>>,
    /// Daemon events, once a preview has started.
    events: Option<mpsc::Receiver<DaemonEvent>>,
}

struct Runner<'a> {
    session: Session<ReviewMsg>,
    sf: Surface,
    app: App,
    env: Env<'a>,
    quit: bool,
}

impl Runner<'_> {
    fn run(&mut self) -> Result<(), String> {
        let first = self.app.queue.next_open(None);
        self.app.open(self.env.store, first);
        self.ensure_plan()?;
        loop {
            self.render()?;
            if self.quit || !self.session.is_open(self.sf) {
                return Ok(());
            }
            let wait = self.wake_in();
            let input = self.session.next(wait).map_err(|e| e.to_string())?;
            match input {
                Some(Input::Msg(msg, _)) => self.handle(msg)?,
                Some(Input::Key(key)) => {
                    if let Some(msg) = self.app.on_key(&key) {
                        self.handle(msg)?;
                    }
                }
                Some(Input::Event(_) | Input::Clipboard(_)) | None => {}
            }
            self.tick();
        }
    }

    fn render(&mut self) -> Result<(), String> {
        let cols = self.session.caps().cols;
        self.app.narrow = cols != 0 && cols < NARROW_COLS;
        self.session
            .render(self.sf, self.app.view())
            .map_err(|e| e.to_string())
    }

    /// Shows `label` while the next blocking call runs.
    fn begin(&mut self, kind: BusyKind, label: impl Into<String>) -> Result<(), String> {
        self.app.busy = Some(Busy {
            kind,
            label: label.into(),
        });
        self.render()?;
        // With every credit spent on earlier frames the busy frame waits for an ack, and acks
        // are read only while the session is polled, which the blocking call is about to stop.
        self.session
            .pump(Duration::from_millis(30))
            .map_err(|e| e.to_string())
    }

    fn finish(&mut self) {
        self.app.busy = None;
    }

    /// Drops input typed while a change to the library ran, so a held key or a double click
    /// doesn't act on whatever the surface moved on to (the next item, say).
    fn discard_input(&mut self) -> Result<(), String> {
        while self
            .session
            .next(Some(Duration::ZERO))
            .map_err(|e| e.to_string())?
            .is_some()
        {}
        Ok(())
    }

    fn handle(&mut self, msg: ReviewMsg) -> Result<(), String> {
        match msg {
            ReviewMsg::Choose(choice) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.choose(choice);
                }
                self.ensure_plan()?;
            }
            ReviewMsg::Activate(choice) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.choose(choice);
                }
                self.apply()?;
            }
            ReviewMsg::MoveChoice(delta) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.move_choice(delta);
                }
                self.ensure_plan()?;
            }
            ReviewMsg::Apply => self.apply()?,
            ReviewMsg::AsIs => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.choice = Choice::AsIs;
                }
                self.apply()?;
            }
            ReviewMsg::Skip => self.skip()?,
            ReviewMsg::Next => {
                self.stop_preview();
                self.app.advance(self.env.store);
                self.ensure_plan()?;
            }
            ReviewMsg::Undo => self.undo()?,
            ReviewMsg::SelectFile(index) => {
                if let Some(screen) = self.app.screen.as_mut()
                    && index < screen.payload.group.files.len()
                {
                    screen.file_cursor = index;
                }
            }
            ReviewMsg::MoveFile(delta) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.move_file(delta);
                }
            }
            ReviewMsg::PreviewFile(index) => self.preview(index)?,
            ReviewMsg::TogglePreview => {
                let Some(screen) = self.app.screen.as_ref() else {
                    return Ok(());
                };
                if screen.previewing.is_some() {
                    self.stop_preview();
                } else {
                    let at = screen.file_cursor;
                    self.preview(at)?;
                }
            }
            ReviewMsg::View(view) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.view = view;
                }
            }
            ReviewMsg::StepView(delta) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.view = screen.view.step(delta);
                }
            }
            ReviewMsg::RetryPlan => {
                if let Some(screen) = self.app.screen.as_mut() {
                    let choice = screen.choice;
                    screen.plans.remove(&choice);
                }
                self.env.library = None;
                self.ensure_plan()?;
            }
            ReviewMsg::OpenMbid => self.open_prompt(PromptKind::Mbid)?,
            ReviewMsg::OpenAttr => self.open_prompt(PromptKind::Attr)?,
            ReviewMsg::FocusPrompt => self.focus_prompt()?,
            ReviewMsg::PromptClear => {
                if let Some(p) = self.app.screen.as_mut().and_then(|s| s.prompt.as_mut()) {
                    p.text.clear();
                    p.cursor = 0;
                }
            }
            ReviewMsg::PromptCancel => self.close_prompt()?,
            ReviewMsg::PromptSubmit => self.submit_prompt()?,
            ReviewMsg::ToggleKeys => self.app.keys_open = !self.app.keys_open,
            ReviewMsg::ResumePending => {
                let first = self.app.queue.next_open(None);
                self.app.open(self.env.store, first);
                self.ensure_plan()?;
            }
            ReviewMsg::Quit => {
                self.stop_preview();
                self.quit = true;
            }
        }
        Ok(())
    }

    // ----- plans ---------------------------------------------------------

    /// Works out where the selection's files would land and what tags it would change, once per
    /// selection. The library is read once and kept until an import or undo changes it.
    fn ensure_plan(&mut self) -> Result<(), String> {
        let Some(screen) = self.app.screen.as_ref() else {
            return Ok(());
        };
        if screen.plans.contains_key(&screen.choice) {
            return Ok(());
        }
        // Reading the whole library is the slow part; the rest of a plan takes a few ms.
        let cold = self.env.library.is_none();
        if cold {
            self.begin(BusyKind::Plan, "Working out destinations…")?;
        }
        if let Some(screen) = self.app.screen.as_mut() {
            let choice = screen.choice;
            let slot = match plan_choice(&mut self.env, screen) {
                Ok(plan) => PlanSlot::Ready(plan),
                Err(why) => PlanSlot::Failed(why.to_string()),
            };
            screen.plans.insert(choice, slot);
        }
        if cold {
            self.finish();
        }
        Ok(())
    }

    // ----- apply, skip, undo -------------------------------------------------

    fn apply(&mut self) -> Result<(), String> {
        let Some(screen) = self.app.screen.as_ref() else {
            return Ok(());
        };
        let (id, choice, title) = (screen.id, screen.choice, screen.choice_title());
        let attrs = screen.attrs.clone();
        let kind = match choice {
            Choice::Candidate(_) => BusyKind::Apply,
            Choice::AsIs => BusyKind::AsIs,
        };
        self.begin(kind, format!("Importing {title}…"))?;
        let result = match choice {
            Choice::Candidate(i) => apply_review_candidate(
                self.env.store,
                self.env.config,
                self.env.root,
                id,
                i,
                &attrs,
                Some(&self.env.http),
            ),
            Choice::AsIs => {
                apply_review_as_is(self.env.store, self.env.config, self.env.root, id, &attrs)
            }
        };
        self.finish();
        self.discard_input()?;
        match result {
            Ok(summary) => {
                self.imported(choice, summary);
                self.ensure_plan()?;
            }
            Err(why) => self.app.fail("Couldn't import", why),
        }
        Ok(())
    }

    fn imported(&mut self, choice: Choice, summary: ImportedReleaseSummary) {
        self.stop_preview();
        self.env.library = None;
        let tracks = plural(summary.track_count, "track", "tracks");
        let text = match choice {
            Choice::Candidate(_) => format!("Imported {} · {tracks}", summary.release_title),
            Choice::AsIs => format!("Imported {} as-is · {tracks}", summary.release_title),
        };
        let hook_sub = summary
            .hook_warnings
            .first()
            .map(|w| format!("Hook `{}` failed: {}", w.hook, w.message));
        match summary.batch_id {
            Some(batch_id) => {
                self.app.settle(
                    self.env.store,
                    Outcome::Imported { batch_id },
                    summary.release_title.clone(),
                );
                self.app.notify(Tone::Success, text, hook_sub, true);
            }
            None => {
                // An import that journals nothing cannot be undone; leave the item where it is.
                self.app.advance(self.env.store);
                self.app.notify(Tone::Success, text, hook_sub, false);
            }
        }
    }

    fn skip(&mut self) -> Result<(), String> {
        let Some(screen) = self.app.screen.as_ref() else {
            return Ok(());
        };
        let (id, title) = (screen.id, screen.local_album());
        match skip_review_item(self.env.store, id) {
            Ok(()) => {
                self.stop_preview();
                self.app
                    .settle(self.env.store, Outcome::Skipped, title.clone());
                self.app
                    .notify(Tone::Success, format!("Skipped {title}"), None, true);
                self.ensure_plan()?;
            }
            Err(why) => self.app.fail("Couldn't skip", why),
        }
        Ok(())
    }

    fn undo(&mut self) -> Result<(), String> {
        let Some(last) = self.app.queue.settled.last().cloned() else {
            self.app.notify(Tone::Info, "Nothing to undo", None, false);
            return Ok(());
        };
        let id = self.app.queue.items[last.index].id;
        self.begin(BusyKind::Undo, format!("Undoing {}…", last.label))?;
        let result = match last.outcome {
            Outcome::Imported { batch_id } => {
                match apply_undo(self.env.store, self.env.root, Some(batch_id)) {
                    // Undone elsewhere (`clio undo`) already: the item is open again too.
                    Ok(_) | Err(OpsError::AlreadyUndone(_)) => Ok(()),
                    Err(why) => Err(why.to_string()),
                }
            }
            Outcome::Skipped => reopen_review_item(self.env.store, id).map_err(|e| e.to_string()),
        };
        self.finish();
        self.discard_input()?;
        match result {
            Ok(()) => {
                self.stop_preview();
                self.env.library = None;
                self.app.unsettle(self.env.store);
                let what = match last.outcome {
                    Outcome::Imported { .. } => "Import undone",
                    Outcome::Skipped => "Skip undone",
                };
                self.app.notify(
                    Tone::Info,
                    what,
                    Some(format!("{} is pending again", last.label)),
                    false,
                );
                self.ensure_plan()?;
            }
            Err(why) => self.app.fail("Couldn't undo", why),
        }
        Ok(())
    }

    // ----- prompt ----------------------------------------------------------

    fn open_prompt(&mut self, kind: PromptKind) -> Result<(), String> {
        if let Some(screen) = self.app.screen.as_mut() {
            screen.prompt = Some(PromptState::new(kind));
            self.focus_prompt()?;
        }
        Ok(())
    }

    fn focus_prompt(&mut self) -> Result<(), String> {
        self.session
            .focus(self.sf, Some(PROMPT_INPUT_ID))
            .map_err(|e| e.to_string())
    }

    fn close_prompt(&mut self) -> Result<(), String> {
        if let Some(screen) = self.app.screen.as_mut() {
            screen.prompt = None;
        }
        self.session.focus(self.sf, None).map_err(|e| e.to_string())
    }

    fn submit_prompt(&mut self) -> Result<(), String> {
        let Some(prompt) = self.app.screen.as_ref().and_then(|s| s.prompt.clone()) else {
            return Ok(());
        };
        let value = prompt.text.trim().to_string();
        if value.is_empty() {
            return Ok(());
        }
        match prompt.kind {
            PromptKind::Attr => match AttrEdit::parse_set(&value) {
                Ok(AttrEdit {
                    key,
                    value: Some(v),
                }) => {
                    if let Some(screen) = self.app.screen.as_mut() {
                        screen.add_attr(key.clone(), v.clone());
                    }
                    self.close_prompt()?;
                    self.app
                        .notify(Tone::Success, format!("Added {key}={v}"), None, false);
                    self.ensure_plan()?;
                }
                Ok(_) => self
                    .app
                    .fail("Couldn't add the attribute", "it needs a value"),
                Err(why) => self.app.fail("Couldn't add the attribute", why),
            },
            PromptKind::Mbid => {
                let Some(id) = self.app.screen.as_ref().map(|s| s.id) else {
                    return Ok(());
                };
                self.begin(BusyKind::Mbid, "Looking up the release on MusicBrainz…")?;
                let result = add_review_mbid_candidate(self.env.store, id, &value, &self.env.http);
                self.finish();
                self.discard_input()?;
                match result {
                    Ok(payload) => {
                        if let Some(screen) = self.app.screen.as_mut() {
                            screen.payload = payload;
                            screen.plans.clear();
                            screen.choose(Choice::Candidate(0));
                        }
                        self.close_prompt()?;
                        self.app.notify(
                            Tone::Success,
                            "Added the release as candidate 1",
                            None,
                            false,
                        );
                        self.ensure_plan()?;
                    }
                    // The prompt stays open with what was typed, to fix and try again.
                    Err(why) => self.app.fail("MusicBrainz lookup failed", why),
                }
            }
        }
        Ok(())
    }

    // ----- preview -----------------------------------------------------------

    /// Starts previewing `file`, or stops when it is the one playing.
    fn preview(&mut self, file: usize) -> Result<(), String> {
        let Some(screen) = self.app.screen.as_ref() else {
            return Ok(());
        };
        let Some(summary) = screen.file(file) else {
            return Ok(());
        };
        if screen.previewing.as_ref().is_some_and(|p| p.file == file) {
            self.stop_preview();
            return Ok(());
        }
        let path = summary.abs_path.clone();
        let length = Duration::from_millis(summary.length_ms);
        let name = summary.file_name.clone();

        let started_ms = unix_now_ms();
        self.begin(BusyKind::Preview, format!("Starting {name}…"))?;
        let reply = self.env.rt.block_on(send_request(
            self.env.socket_path,
            self.env.spawn_ctx,
            &DaemonRequest::PreviewFile { path },
        ));
        self.finish();
        match reply {
            Ok(DaemonResponse::Ok { .. }) => {
                if let Some(screen) = self.app.screen.as_mut() {
                    screen.file_cursor = file;
                    screen.previewing = Some(Preview {
                        file,
                        started_ms,
                        until: (!length.is_zero()).then(|| Instant::now() + length + PREVIEW_SLACK),
                    });
                }
                self.watch_daemon();
            }
            Ok(DaemonResponse::Err { message }) => self.app.fail("Couldn't preview", message),
            Err(why) => self.app.fail("Couldn't preview", why),
        }
        Ok(())
    }

    fn stop_preview(&mut self) {
        let Some(screen) = self.app.screen.as_mut() else {
            return;
        };
        if screen.previewing.take().is_some() {
            let _ = self.env.rt.block_on(send_request(
                self.env.socket_path,
                self.env.spawn_ctx,
                &DaemonRequest::Stop,
            ));
        }
    }

    /// Listens to the daemon while a preview runs: another track starting or playback stopping
    /// ends it. Started on the first preview so that reviewing alone never wakes the daemon.
    fn watch_daemon(&mut self) {
        if self.env.events.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<DaemonEvent>();
        let waker = self.session.waker();
        let socket = self.env.socket_path.to_path_buf();
        let ctx = self.env.spawn_ctx.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            // The daemon opens a subscription with a snapshot of how things stand, not of a
            // change; for a daemon this preview just started its anchor is newer than the preview.
            let mut initial = true;
            let _ = rt.block_on(subscribe_events(&socket, &ctx, |event| {
                if std::mem::take(&mut initial) {
                    return Ok(());
                }
                if tx.send(event).is_err() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "review closed",
                    ));
                }
                if let Some(w) = &waker {
                    w.wake();
                }
                Ok(())
            }));
        });
        self.env.events = Some(rx);
    }

    fn wake_in(&self) -> Option<Duration> {
        let until = self.app.screen.as_ref()?.previewing.as_ref()?.until?;
        Some(until.saturating_duration_since(Instant::now()))
    }

    /// Applies what the daemon reported and the clock says about the preview.
    fn tick(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.env.events {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        let Some(screen) = self.app.screen.as_mut() else {
            return;
        };
        let failure = events
            .into_iter()
            .filter_map(|event| screen.on_daemon_event(event))
            .next_back();
        screen.expire_preview(Instant::now());
        if let Some(message) = failure {
            self.app.fail("Preview stopped", message);
        }
    }
}

/// The import plan for the screen's selection.
fn plan_choice(env: &mut Env<'_>, screen: &mut Screen) -> Result<ImportPlan, ImportError> {
    let library = match &mut env.library {
        Some(library) => library,
        none => none.insert(env.store.load_all_present_releases()?),
    };
    match screen.choice {
        Choice::Candidate(i) => {
            let tags = screen
                .tags
                .get_or_insert_with(|| IncomingTags::read(&screen.payload.group));
            plan_candidate_import(
                library,
                env.config,
                env.root,
                &screen.payload,
                i,
                &screen.attrs,
                tags,
            )
        }
        Choice::AsIs => plan_as_is_import(
            library,
            env.config,
            env.root,
            &screen.payload,
            &screen.attrs,
        ),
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
    let pending = store
        .list_review_items(Some("pending"))
        .map_err(|e| e.to_string())?;
    let http = CachedHttpClient::new(Some(cache_dir)).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))?;

    let mut runner = Runner {
        session,
        sf,
        app: App::new(pending, base_attrs),
        env: Env {
            store,
            config,
            root,
            http,
            rt,
            socket_path,
            spawn_ctx,
            library: None,
            events: None,
        },
        quit: false,
    };
    let outcome = runner.run();
    let Runner { session, app, .. } = runner;
    session.close().map_err(|e| e.to_string())?;
    outcome?;

    let (imported, skipped, open) = (
        app.queue.imported(),
        app.queue.skipped(),
        app.queue.open_count(),
    );
    let mut line = format!("Review session finished: {imported} imported, {skipped} skipped");
    if open > 0 {
        line.push_str(&format!(", {open} left pending"));
    }
    println!("{line}.");
    for item in app.queue.problems() {
        eprintln!(
            "  ! review #{} ({}): {}",
            item.id,
            item.source_dir,
            item.problem.as_deref().unwrap_or_default()
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::{IncomingGroup, TrackMapping};
    use crate::model::ProvenanceSource;
    use crate::provider::{CatalogRelease, CatalogTrack};
    use std::path::PathBuf;

    fn file(name: &str, title: &str) -> IncomingFileSummary {
        IncomingFileSummary {
            abs_path: PathBuf::from(format!("/incoming/Tyranny/{name}")),
            file_name: name.to_string(),
            title: Some(title.to_string()),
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
        }
    }

    fn candidate(title: &str, score: f64) -> MatchCandidate {
        MatchCandidate {
            release: CatalogRelease {
                mb_release_id: "12345678-1234-1234-1234-123456789abc".to_string(),
                mb_release_group_id: None,
                title: title.to_string(),
                album_artist: "Justin Bell".to_string(),
                album_artists: vec!["Justin Bell".to_string()],
                mb_album_artist_ids: Vec::new(),
                year: Some(2016),
                release_date: None,
                original_year: Some(2016),
                original_release_date: None,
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
                    work: None,
                    mb_work_id: None,
                    work_composer: None,
                    isrc: None,
                    credits: Vec::new(),
                }],
                source: ProvenanceSource::MusicBrainz,
            },
            score,
            mappings: vec![TrackMapping {
                incoming_index: 0,
                catalog_index: 0,
                title_similarity: 1.0,
                duration_delta_ms: Some(500),
            }],
            unmatched_incoming: 0,
            missing_catalog: 0,
            reasons: vec!["title match".to_string()],
        }
    }

    fn payload(candidates: Vec<MatchCandidate>) -> ReviewItemPayload {
        ReviewItemPayload {
            group: IncomingGroup {
                source_dir: PathBuf::from("/incoming/Tyranny"),
                files: vec![file("01.flac", "Terratus"), file("02.flac", "Second")],
                local_cover: None,
            },
            candidates,
            mode: ImportMode::Reflink,
            extra_attrs: Vec::new(),
        }
    }

    fn row(id: i64) -> ReviewRow {
        ReviewRow {
            id,
            source_dir: "/incoming/Tyranny".to_string(),
            status: "pending".to_string(),
            reason: "low_confidence".to_string(),
            best_score: Some(0.82),
            payload_json: "{}".to_string(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn screen(candidates: Vec<MatchCandidate>) -> Screen {
        Screen::new(row(7), payload(candidates), Vec::new())
    }

    fn app_on(screen: Screen) -> App {
        let mut app = App::new(vec![row(7), row(8)], &[]);
        app.queue.cursor = Some(0);
        app.screen = Some(screen);
        app
    }

    /// Every `keys` prop on a button in the view, and every span styled as a key.
    fn visible_keys(view: &View<ReviewMsg>) -> (Vec<String>, usize) {
        /// Spans styled with the `key` token anywhere in a node's props (text, kv items, …).
        fn key_spans(value: &serde_json::Value) -> usize {
            match value {
                serde_json::Value::Object(map) => {
                    let own = map.contains_key("t")
                        && map
                            .get("s")
                            .and_then(|s| s.as_str())
                            .is_some_and(|s| s.split(' ').any(|t| t == "key"));
                    usize::from(own) + map.values().map(key_spans).sum::<usize>()
                }
                serde_json::Value::Array(items) => items.iter().map(key_spans).sum(),
                _ => 0,
            }
        }
        fn walk(node: &serde_json::Value, buttons: &mut Vec<String>, spans: &mut usize) {
            let props = &node["p"];
            if node["k"] == "button"
                && let Some(keys) = props["keys"].as_array()
            {
                buttons.push(
                    keys.iter()
                        .filter_map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join("+"),
                );
            }
            *spans += key_spans(props);
            for child in node["c"].as_array().into_iter().flatten() {
                walk(child, buttons, spans);
            }
        }
        let (mut buttons, mut spans) = (Vec::new(), 0);
        for region in view.regions().into_iter().flatten() {
            walk(&region.to_json(), &mut buttons, &mut spans);
        }
        (buttons, spans)
    }

    #[test]
    fn views_reconcile_in_every_state() {
        let reconciles = |app: &App| {
            tern_sdk::reconcile::Doc::from_view(app.view()).expect("unique sibling keys")
        };

        let mut app = app_on(screen(vec![candidate(
            "Tyranny (Original Soundtrack)",
            0.82,
        )]));
        reconciles(&app);
        assert!(app.view().plain(100).contains("Tyranny"));

        for view in FileView::ALL {
            app.screen.as_mut().unwrap().view = view;
            reconciles(&app);
        }

        app.screen.as_mut().unwrap().prompt = Some(PromptState::new(PromptKind::Attr));
        app.screen
            .as_mut()
            .unwrap()
            .prompt
            .as_mut()
            .unwrap()
            .insert("soundtrack=game");
        reconciles(&app);
        assert!(app.view().plain(100).contains("Set a release attribute"));
        app.screen.as_mut().unwrap().prompt = None;

        app.narrow = true;
        reconciles(&app);
        app.narrow = false;

        app.busy = Some(Busy {
            kind: BusyKind::Apply,
            label: "Importing Tyranny…".to_string(),
        });
        reconciles(&app);
        assert!(app.view().plain(100).contains("Importing Tyranny"));
        app.busy = None;

        app.keys_open = true;
        reconciles(&app);
        assert!(app.view().plain(100).contains("Keyboard shortcuts"));
        app.keys_open = false;

        app.notify(Tone::Success, "Imported Tyranny · 2 tracks", None, true);
        reconciles(&app);

        // Once something is settled the head keeps an Undo for it, wide or narrow.
        assert!(!app.view().plain(100).contains("Undo import"));
        app.queue.settled.push(Settled {
            index: 1,
            outcome: Outcome::Imported { batch_id: 3 },
            label: "Earlier".to_string(),
        });
        reconciles(&app);
        assert!(app.view().plain(100).contains("Undo import"));
        app.narrow = true;
        reconciles(&app);
        assert!(app.view().plain(100).contains("Undo import"));
        app.narrow = false;

        // No candidates: the as-is row alone, and a plan error where the plan would be.
        let mut bare = app_on(screen(Vec::new()));
        reconciles(&bare);
        bare.screen
            .as_mut()
            .unwrap()
            .plans
            .insert(Choice::AsIs, PlanSlot::Failed("boom".to_string()));
        bare.screen.as_mut().unwrap().view = FileView::Destination;
        reconciles(&bare);
        assert!(
            bare.view()
                .plain(100)
                .contains("Couldn't work out where the files go")
        );

        // The walk is over, with and without items left pending.
        let mut done = App::new(Vec::new(), &[]);
        reconciles(&done);
        assert!(done.view().plain(100).contains("Nothing to review"));
        done = App::new(vec![row(7)], &[]);
        reconciles(&done);
        assert!(done.view().plain(100).contains("Review 1 left pending"));
    }

    #[test]
    fn keycaps_show_on_the_primary_action_of_a_wide_pane_only() {
        let mut app = app_on(screen(vec![candidate("Tyranny", 0.82)]));

        let (buttons, legend) = visible_keys(&app.view());
        assert_eq!(buttons, ["enter"], "only Apply carries a keycap");
        assert_eq!(legend, 3, "at most four keys in the legend");

        // A prompt takes over the primary: its Confirm shows the key, Apply loses it.
        app.screen.as_mut().unwrap().prompt = Some(PromptState::new(PromptKind::Mbid));
        let (buttons, legend) = visible_keys(&app.view());
        assert_eq!(buttons, ["enter"]);
        assert_eq!(legend, 0);
        app.screen.as_mut().unwrap().prompt = None;

        // The key sheet lists every key once, so nothing else on the page repeats one.
        app.keys_open = true;
        let (buttons, legend) = visible_keys(&app.view());
        assert!(buttons.is_empty());
        assert!(legend >= 10, "the sheet lists the bindings");
        app.keys_open = false;

        // A phone shows no keycaps and no legend.
        app.narrow = true;
        let (buttons, legend) = visible_keys(&app.view());
        assert!(buttons.is_empty());
        assert_eq!(legend, 0);

        // The legend lists only keys that do something: with no candidates there is nothing for
        // the arrows to move.
        let bare = app_on(screen(Vec::new()));
        let (_, legend) = visible_keys(&bare.view());
        assert_eq!(legend, 2, "views and the key sheet");
    }

    #[test]
    fn a_preview_ends_when_playback_stops_or_moves_on_but_not_when_it_pauses() {
        use crate::daemon::PlaybackSnapshot;
        let snapshot = |state, anchor_unix_ms| {
            Box::new(PlaybackSnapshot {
                state,
                anchor_unix_ms,
                ..PlaybackSnapshot::default()
            })
        };
        let now = Instant::now();
        let previewing = |until| {
            let mut s = screen(Vec::new());
            s.previewing = Some(Preview {
                file: 0,
                started_ms: 1_000,
                until,
            });
            s
        };

        // The preview pausing a playing queue is not the end of the preview.
        let mut s = previewing(None);
        let paused = DaemonEvent::State {
            snapshot: snapshot(PlaybackStatusKind::Paused, 2_000),
        };
        assert_eq!(s.on_daemon_event(paused), None);
        assert!(s.previewing.is_some());

        // A state from before the preview began says nothing about it.
        let earlier = DaemonEvent::State {
            snapshot: snapshot(PlaybackStatusKind::Stopped, 900),
        };
        assert_eq!(s.on_daemon_event(earlier), None);
        assert!(s.previewing.is_some());

        // Playback stopping, or another track starting, after it began ends it.
        for state in [PlaybackStatusKind::Stopped, PlaybackStatusKind::Playing] {
            let mut s = previewing(None);
            let event = DaemonEvent::State {
                snapshot: snapshot(state, 2_000),
            };
            assert_eq!(s.on_daemon_event(event), None);
            assert!(s.previewing.is_none(), "{state:?} ends the preview");
        }

        // A daemon error ends it and says why.
        let mut s = previewing(None);
        let error = DaemonEvent::Error {
            message: "mpv exited".to_string(),
        };
        assert_eq!(s.on_daemon_event(error), Some("mpv exited".to_string()));
        assert!(s.previewing.is_none());

        // Nothing is reported when a preview plays out, so the clock ends it.
        let mut s = previewing(Some(now + Duration::from_secs(5)));
        s.expire_preview(now);
        assert!(s.previewing.is_some());
        s.expire_preview(now + Duration::from_secs(5));
        assert!(s.previewing.is_none());
    }

    #[test]
    fn escape_backs_out_one_layer_and_never_quits() {
        let mut app = app_on(screen(vec![candidate("Tyranny", 0.82)]));
        let esc = Key::named("escape");
        assert!(app.on_key(&esc).is_none(), "nothing to back out of");

        app.keys_open = true;
        assert!(matches!(app.on_key(&esc), Some(ReviewMsg::ToggleKeys)));
        app.keys_open = false;

        app.screen.as_mut().unwrap().prompt = Some(PromptState::new(PromptKind::Attr));
        assert!(matches!(app.on_key(&esc), Some(ReviewMsg::PromptCancel)));
        // In a prompt, the letters that act elsewhere are typed instead.
        let typed = Key {
            text: Some("q".to_string()),
            ..Key::named("q")
        };
        assert!(app.on_key(&typed).is_none());
        assert_eq!(
            app.screen.as_ref().unwrap().prompt.as_ref().unwrap().text,
            "q"
        );
        app.screen.as_mut().unwrap().prompt = None;

        assert!(matches!(
            app.on_key(&Key::named("q")),
            Some(ReviewMsg::Quit)
        ));
    }

    #[test]
    fn a_choice_that_names_no_row_resolves_to_the_default() {
        let mut s = screen(vec![candidate("A", 0.9), candidate("B", 0.8)]);
        s.choose(Choice::Candidate(1));
        assert_eq!(s.choice, Choice::Candidate(1));

        s.choose(Choice::Candidate(9));
        assert_eq!(
            s.choice,
            Choice::Candidate(0),
            "cleared to the first candidate"
        );
        s.choose(Choice::from_row_id("nonsense"));
        assert_eq!(s.choice, Choice::Candidate(0));

        // Without candidates the only row is as-is.
        let mut bare = screen(Vec::new());
        assert_eq!(bare.choice, Choice::AsIs);
        bare.choose(Choice::Candidate(0));
        assert_eq!(bare.choice, Choice::AsIs);

        // Moving walks the candidates, then the as-is row, and stops at both ends.
        s.move_choice(-1);
        assert_eq!(s.choice, Choice::Candidate(0));
        s.move_choice(1);
        s.move_choice(1);
        assert_eq!(s.choice, Choice::AsIs);
        s.move_choice(1);
        assert_eq!(s.choice, Choice::AsIs);
    }

    #[test]
    fn an_attribute_added_twice_keeps_one_value() {
        let mut s = screen(Vec::new());
        s.add_attr("soundtrack".to_string(), "game".to_string());
        s.add_attr("mood".to_string(), "rainy".to_string());
        s.add_attr("Soundtrack".to_string(), "score".to_string());
        assert_eq!(
            s.attrs,
            [
                ("soundtrack".to_string(), "score".to_string()),
                ("mood".to_string(), "rainy".to_string())
            ]
        );
    }

    #[test]
    fn the_queue_walks_open_items_and_undo_returns_to_the_settled_one() {
        let mut store = Store::open_in_memory().unwrap();
        let ids: Vec<i64> = (0..3)
            .map(|i| {
                let payload = serde_json::to_string(&payload(Vec::new())).unwrap();
                store
                    .enqueue_review(&format!("/incoming/{i}"), "unmatched", None, &payload, 0)
                    .unwrap()
            })
            .collect();
        let rows = store.list_review_items(Some("pending")).unwrap();
        let mut app = App::new(rows, &[("mood".to_string(), "rainy".to_string())]);
        app.open(&store, app.queue.next_open(None));
        assert_eq!(app.queue.cursor, Some(0));

        // Settle the first, leave the second pending with Next, settle the third.
        app.settle(&store, Outcome::Skipped, "first".to_string());
        assert_eq!(app.queue.cursor, Some(1));
        app.screen
            .as_mut()
            .unwrap()
            .add_attr("era".to_string(), "90s".to_string());
        app.advance(&store);
        assert_eq!(app.queue.cursor, Some(2));
        app.settle(
            &store,
            Outcome::Imported { batch_id: 5 },
            "third".to_string(),
        );

        // The walk is over, with the second item still open.
        assert!(app.screen.is_none());
        assert_eq!(app.queue.cursor, None);
        assert_eq!(app.queue.open_count(), 1);
        assert_eq!((app.queue.imported(), app.queue.skipped()), (1, 1));

        // Undo takes back the last settled item and returns to it.
        let undone = app.unsettle(&store).unwrap();
        assert_eq!(undone.outcome, Outcome::Imported { batch_id: 5 });
        assert_eq!(app.queue.cursor, Some(2));
        assert_eq!(app.screen.as_ref().unwrap().id, ids[2]);
        assert_eq!(app.queue.open_count(), 2);

        // Leaving item 1 kept what the user added to it for when it comes back.
        app.open(&store, Some(1));
        assert_eq!(
            app.screen.as_ref().unwrap().attrs,
            [
                ("mood".to_string(), "rainy".to_string()),
                ("era".to_string(), "90s".to_string())
            ]
        );
    }

    #[test]
    fn an_item_that_fails_to_load_is_reported_and_skipped_over() {
        let mut store = Store::open_in_memory().unwrap();
        let good = serde_json::to_string(&payload(Vec::new())).unwrap();
        store
            .enqueue_review("/incoming/broken", "unmatched", None, "{not json", 0)
            .unwrap();
        store
            .enqueue_review("/incoming/fine", "unmatched", None, &good, 0)
            .unwrap();
        let rows = store.list_review_items(Some("pending")).unwrap();
        let mut app = App::new(rows, &[]);
        app.open(&store, app.queue.next_open(None));

        assert_eq!(
            app.queue.cursor,
            Some(1),
            "the broken first item is passed over"
        );
        assert!(app.queue.items[0].problem.is_some());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Couldn't load"))
        );
        assert_eq!(app.queue.open_count(), 1);

        // When nothing loads, the walk ends with the failures listed.
        let mut broken = App::new(vec![row(1)], &[]);
        let empty = Store::open_in_memory().unwrap();
        broken.open(&empty, broken.queue.next_open(None));
        assert!(broken.screen.is_none());
        assert!(
            broken
                .view()
                .plain(100)
                .contains("Couldn't load 1 review item")
        );
    }

    #[test]
    fn tag_change_table_names_shared_and_per_file_changes() {
        use crate::import::{ImportPlan, PlannedFile};
        let change = |field: &str, before: Option<&str>, after: &str| TagFieldDiff {
            field: field.to_string(),
            before: before.map(str::to_string),
            after: Some(after.to_string()),
        };
        let written = |changes: Vec<TagFieldDiff>| PlannedFile {
            dest: Some(PlannedDest {
                rel_path: "Artists/J/Justin Bell/Tyranny/01 Terratus.flac".to_string(),
                replaces: false,
            }),
            tag_changes: changes,
            unreadable: None,
        };
        let plan = ImportPlan {
            mode: ImportMode::Reflink,
            files: vec![
                written(vec![
                    change("album", Some("Tyranny"), "Tyranny (OST)"),
                    change("title", Some("terratus"), "Terratus"),
                ]),
                written(vec![
                    change("album", Some("Tyranny"), "Tyranny (OST)"),
                    change("title", Some("second"), "Second"),
                ]),
            ],
        };
        let mut s = screen(vec![candidate("Tyranny (OST)", 0.9)]);
        s.view = FileView::Tags;
        s.plans.insert(Choice::Candidate(0), PlanSlot::Ready(plan));
        let mut app = app_on(s);
        let text = app.view().plain(120);
        assert!(text.contains("All 2 files"), "{text}");
        assert!(text.contains("Tyranny (OST)"));
        assert!(text.contains("Album"));
        // The shared album change, and each file's own title change.
        assert!(text.contains("Terratus") && text.contains("Second"));

        // A narrow pane gets the same changes as a list that wraps, never a table that drops
        // its field column.
        app.narrow = true;
        let view = app.view();
        assert!(tern_sdk::reconcile::Doc::from_view(view.clone()).is_ok());
        let text = view.plain(40);
        assert!(text.contains("All 2 files"), "{text}");
        assert!(text.contains("Album") && text.contains("Tyranny → Tyranny (OST)"));
        assert!(text.contains("Title") && text.contains("terratus → Terratus"));
    }
}
