//! Running the player: applying messages (database reads, daemon requests), keeping the feed and
//! the surface going, and the event loop.

use super::app::{Connection, Phase, PlayerApp};
use super::cover::Covers;
use super::feed::{self, Feed, FeedHandle};
use super::filter::Edited;
use super::keys;
use super::state::{self, PlayerOptions};
use super::view;
use super::{Act, PlayerMsg, PlayerTab, QueueKey, Seek, Target, Volume, plural};
use crate::config::LoadedConfig;
use crate::daemon::{
    DaemonEvent, DaemonRequest, DaemonResponse, PlaybackSnapshot, SpawnContext, send_request,
    unix_now_ms,
};
use crate::player::queue::{QueueEntry, RepeatMode};
use crate::store::Store;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tern_sdk::{Error as TernError, Event, Font, Input, Options, Session, Surface, SurfaceOptions};

/// The input field's id: `main` > `toolbar` > `filter` (its field) > `search`. A test in `view`
/// keeps it in step with the toolbar.
pub(super) const SEARCH_INPUT_ID: &str = "main.toolbar.filter.search";

type Reply = (PlaybackSnapshot, Option<Vec<QueueEntry>>);

enum Flow {
    Continue,
    Quit,
}

/// Where the tracks of a release or track go in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Replace,
    Next,
    Append,
}

fn next_repeat_mode(cur: RepeatMode) -> RepeatMode {
    match cur {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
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

    fn load_covers(&mut self, app: &mut PlayerApp) {
        let session = &mut self.session;
        app.load_covers(|bytes, mime| session.blob(bytes, Some(mime)).ok());
    }
}

/// What applying a message needs: the database, the daemon and the event feed.
struct Shell<'a> {
    store: Store,
    rt: tokio::runtime::Runtime,
    socket: &'a Path,
    spawn_ctx: &'a SpawnContext,
    approx_threshold: f64,
    state_file: PathBuf,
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
        app.reload_lists(&self.store, self.approx_threshold);
        app.reload_totals(&self.store, self.approx_threshold);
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

    /// Writes the state file when the tab or the applied query changed since it was last written.
    fn persist(&self, app: &mut PlayerApp) {
        let now = app.to_save();
        if app.persisted == now {
            return;
        }
        let written = state::save(&self.state_file, &now);
        app.persisted = now;
        if let Err(e) = written
            && !app.persist_failed
        {
            app.persist_failed = true;
            app.toast_error(format!("Couldn't save the player's state: {e}"));
        }
    }

    fn apply(&self, app: &mut PlayerApp, ui: &mut Ui, msg: PlayerMsg) -> Result<Flow, TernError> {
        // Pointing or pressing anything but the filter takes the keys away from it.
        if !msg.keeps_filter_focus() && app.filter.is_editing() {
            app.filter.blur();
            ui.focus(None)?;
        }
        let threshold = self.approx_threshold;
        match msg {
            PlayerMsg::Noop => {}
            PlayerMsg::Quit => {
                self.persist(app);
                return Ok(Flow::Quit);
            }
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
                    app.reload_lists(&self.store, threshold);
                }
            },
            PlayerMsg::ClearFilter => {
                if app.filter.clear() {
                    app.reload_lists(&self.store, threshold);
                }
                ui.focus(None)?;
            }
            PlayerMsg::SetIdiom(idiom) => {
                if app.filter.set_idiom(idiom) {
                    app.reload_lists(&self.store, threshold);
                }
            }
            PlayerMsg::Sort(tab, sort) => app.sort_list(&self.store, threshold, tab, sort),
            PlayerMsg::More => {
                app.loading_more = true;
                ui.render(app)?;
                app.load_more(&self.store, threshold);
                app.loading_more = false;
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
            PlayerMsg::ToggleKeys => app.keys_open = !app.keys_open,
            PlayerMsg::Refresh => {
                app.refreshing = true;
                ui.render(app)?;
                self.refresh(app);
                app.refreshing = false;
            }
        }
        app.ensure_details(&self.store);
        self.persist(app);
        Ok(Flow::Continue)
    }

    fn refresh(&self, app: &mut PlayerApp) {
        app.reload_lists(&self.store, self.approx_threshold);
        app.reload_totals(&self.store, self.approx_threshold);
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
                    let next = index.min(app.queue.len().saturating_sub(1));
                    app.queue_sel = QueueKey::at(&app.queue, next);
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
    options: PlayerOptions,
) -> Result<(), String> {
    let store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))?;
    let state_file = state::file(&loaded.paths.cache_dir);
    let saved = state::load(&state_file);
    let (query, tab) = options.launch(&saved);
    let mut shell = Shell {
        store,
        rt,
        socket: &loaded.paths.socket_path,
        spawn_ctx,
        approx_threshold: loaded.config.import.auto_apply_threshold,
        state_file,
        feed: None,
    };
    let mut app = PlayerApp::new(&query, tab);
    app.persisted = saved;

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
    session
        .stylesheet(sf, "player", Some(view::STYLE))
        .map_err(|e| e.to_string())?;
    app.covers = Covers::new(
        loaded.config.library.root.clone(),
        session.caps().has_kind("image"),
    );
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
        ui.load_covers(app);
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
