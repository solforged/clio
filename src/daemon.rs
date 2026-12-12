use crate::config::{AppPaths, Config};
use crate::player::backend::{AudioBackend, BackendEvent, MpvBackend, NullBackend};
use crate::player::queue::{Queue, QueueEntry, RepeatMode};
use crate::query::Query;
use crate::store::{
    ListOptions, ListenRecord, PersistedPlaybackState, Store, StoreError, unix_now_secs,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};

const PREV_RESTART_THRESHOLD_MS: u64 = 3_000;
const COUNTED_PLAY_MAX_MS: u64 = 240_000;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("daemon already running at {0}")]
    AlreadyRunning(PathBuf),
    #[error("failed to connect to clio daemon at {0}: {1}")]
    Connect(PathBuf, String),
    #[error("daemon returned error: {0}")]
    Remote(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatusKind {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    pub state: PlaybackStatusKind,
    pub current: Option<QueueEntry>,
    pub cursor: Option<usize>,
    pub queue_len: usize,
    pub position_ms: u64,
    pub anchor_unix_ms: u64,
    pub volume: f64,
    pub repeat: RepeatMode,
    pub backend: String,
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            state: PlaybackStatusKind::Stopped,
            current: None,
            cursor: None,
            queue_len: 0,
            position_ms: 0,
            anchor_unix_ms: unix_now_ms(),
            volume: 1.0,
            repeat: RepeatMode::Off,
            backend: "mpv".to_string(),
        }
    }
}

impl PlaybackSnapshot {
    pub fn extrapolated_position_ms(&self, now_unix_ms: u64) -> u64 {
        let base = if self.state == PlaybackStatusKind::Playing {
            self.position_ms
                .saturating_add(now_unix_ms.saturating_sub(self.anchor_unix_ms))
        } else {
            self.position_ms
        };
        match &self.current {
            Some(c) if c.length_ms > 0 => base.min(c.length_ms),
            _ => base,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Status,
    QueueList,
    PlayQuery {
        query: String,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        next: bool,
        #[serde(default)]
        shuffle: bool,
    },
    PlayRelease {
        release_id: i64,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        next: bool,
        #[serde(default)]
        shuffle: bool,
    },
    PlayTrack {
        track_id: i64,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        next: bool,
        #[serde(default)]
        shuffle: bool,
    },
    PreviewFile {
        path: PathBuf,
    },
    PlayIndex {
        index: usize,
    },
    Pause,
    Resume,
    Stop,
    Next,
    Prev,
    Seek {
        position_ms: u64,
    },
    SeekRelative {
        delta_ms: i64,
    },
    SetVolume {
        volume: f64,
    },
    SetRepeat {
        mode: RepeatMode,
    },
    Shuffle,
    ClearQueue,
    /// Takes the entry at a 0-based position out of the queue.
    Remove {
        index: usize,
    },
    /// Moves the entry at `from` so it ends up at `to` (both 0-based).
    Move {
        from: usize,
        to: usize,
    },
    Subscribe,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok {
        snapshot: Box<PlaybackSnapshot>,
        #[serde(skip_serializing_if = "Option::is_none")]
        queue: Option<Vec<QueueEntry>>,
    },
    Err {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    State { snapshot: Box<PlaybackSnapshot> },
    QueueChanged { len: usize, cursor: Option<usize> },
    Error { message: String },
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub enable_mpris: bool,
    pub null_backend: bool,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            enable_mpris: true,
            null_backend: false,
        }
    }
}

/// Forwarded flags when the client auto-spawns `clio daemon` in the background.
#[derive(Debug, Clone, Default)]
pub struct SpawnContext {
    pub config: Option<PathBuf>,
    pub db: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub socket: Option<PathBuf>,
    pub null_backend: bool,
    pub no_mpris: bool,
}

enum EngineMsg {
    Request {
        req: DaemonRequest,
        reply: oneshot::Sender<DaemonResponse>,
    },
    FireAndForget(DaemonRequest),
    Backend(BackendEvent),
    ShutdownSignal,
}

struct ActiveListen {
    entry: QueueEntry,
    started_at: i64,
    accumulated_ms: u64,
    playing_since: Option<Instant>,
}

impl ActiveListen {
    fn start(entry: QueueEntry, now_secs: i64) -> Self {
        Self {
            entry,
            started_at: now_secs,
            accumulated_ms: 0,
            playing_since: Some(Instant::now()),
        }
    }

    fn pause(&mut self) {
        if let Some(since) = self.playing_since.take() {
            self.accumulated_ms = self
                .accumulated_ms
                .saturating_add(since.elapsed().as_millis() as u64);
        }
    }

    fn resume(&mut self) {
        if self.playing_since.is_none() {
            self.playing_since = Some(Instant::now());
        }
    }

    fn finish(mut self) -> ListenRecord {
        self.pause();
        let half = self.entry.length_ms / 2;
        let threshold = if half == 0 {
            10_000
        } else {
            half.min(COUNTED_PLAY_MAX_MS)
        };
        let completed = self.accumulated_ms >= threshold;
        ListenRecord {
            track_id: Some(self.entry.track_id),
            rel_path: self.entry.rel_path,
            title: self.entry.title,
            artist: self.entry.artist,
            album: self.entry.album,
            started_at: self.started_at,
            played_ms: self.accumulated_ms,
            completed,
        }
    }
}

struct DaemonEngine {
    config: Config,
    root: PathBuf,
    store: Store,
    queue: Queue,
    state: PlaybackStatusKind,
    position_ms: u64,
    anchor_unix_ms: u64,
    volume: f64,
    loaded_in_backend: bool,
    active_listen: Option<ActiveListen>,
    backend: Box<dyn AudioBackend>,
    event_tx: broadcast::Sender<DaemonEvent>,
    shared_snapshot: Arc<RwLock<PlaybackSnapshot>>,
}

impl DaemonEngine {
    fn snapshot(&self) -> PlaybackSnapshot {
        PlaybackSnapshot {
            state: self.state,
            current: self.queue.current().cloned(),
            cursor: self.queue.cursor,
            queue_len: self.queue.len(),
            position_ms: self.position_ms,
            anchor_unix_ms: self.anchor_unix_ms,
            volume: self.volume,
            repeat: self.queue.repeat,
            backend: self.backend.name().to_string(),
        }
    }

    fn publish_state(&self) {
        let snap = self.snapshot();
        if let Ok(mut guard) = self.shared_snapshot.write() {
            *guard = snap.clone();
        }
        let _ = self.event_tx.send(DaemonEvent::State {
            snapshot: Box::new(snap),
        });
    }

    fn publish_queue_changed(&self) {
        let _ = self.event_tx.send(DaemonEvent::QueueChanged {
            len: self.queue.len(),
            cursor: self.queue.cursor,
        });
    }

    fn persist(&mut self) {
        let queue_json = serde_json::to_string(&self.queue.entries).unwrap_or_else(|_| "[]".into());
        let pos = self.current_position_ms();
        let persisted = PersistedPlaybackState {
            queue_json,
            cursor: self.queue.cursor,
            position_ms: pos,
            volume: self.volume,
            repeat_mode: self.queue.repeat.as_str().to_string(),
            updated_at: unix_now_secs(),
        };
        let _ = self.store.save_playback_state(&persisted);
    }

    fn current_position_ms(&self) -> u64 {
        self.snapshot().extrapolated_position_ms(unix_now_ms())
    }

    fn flush_listen(&mut self) {
        if let Some(active) = self.active_listen.take() {
            let record = active.finish();
            if record.played_ms >= 3_000 || record.completed {
                let _ = self.store.record_listen(&record);
            }
        }
    }

    async fn load_current(&mut self, start_ms: u64) -> Result<(), String> {
        let Some(entry) = self.queue.current().cloned() else {
            self.state = PlaybackStatusKind::Stopped;
            self.position_ms = 0;
            self.anchor_unix_ms = unix_now_ms();
            self.loaded_in_backend = false;
            return Ok(());
        };
        let abs = self.root.join(&entry.rel_path);
        self.backend
            .load_file(&abs, start_ms)
            .await
            .map_err(|e| e.to_string())?;
        self.flush_listen();
        self.active_listen = Some(ActiveListen::start(entry, unix_now_secs()));
        self.state = PlaybackStatusKind::Playing;
        self.position_ms = start_ms;
        self.anchor_unix_ms = unix_now_ms();
        self.loaded_in_backend = true;
        self.persist();
        self.publish_state();
        Ok(())
    }

    fn ok_response(&self, queue: Option<Vec<QueueEntry>>) -> DaemonResponse {
        DaemonResponse::Ok {
            snapshot: Box::new(self.snapshot()),
            queue,
        }
    }

    async fn handle_request(&mut self, req: DaemonRequest) -> (DaemonResponse, bool) {
        match req {
            DaemonRequest::Ping | DaemonRequest::Status => (self.ok_response(None), false),
            DaemonRequest::QueueList => (self.ok_response(Some(self.queue.entries.clone())), false),
            DaemonRequest::PlayQuery {
                query,
                append,
                next,
                shuffle,
            } => {
                if query.trim().is_empty() && !append && !next && !shuffle && !self.queue.is_empty()
                {
                    return (self.resume_or_start().await, false);
                }
                let parsed = match Query::parse(&query) {
                    Ok(q) => q,
                    Err(e) => {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                };
                let opts = ListOptions {
                    approx_threshold: self.config.import.auto_apply_threshold,
                    ..Default::default()
                };
                let entries = match self.store.query_queue_entries(&parsed, &opts) {
                    Ok(rows) => rows,
                    Err(e) => {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                };
                (
                    self.enqueue_and_play(entries, append, next, shuffle).await,
                    false,
                )
            }
            DaemonRequest::PlayRelease {
                release_id,
                append,
                next,
                shuffle,
            } => {
                let entries = match self.store.queue_entries_for_release(release_id) {
                    Ok(rows) => rows,
                    Err(e) => {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                };
                (
                    self.enqueue_and_play(entries, append, next, shuffle).await,
                    false,
                )
            }
            DaemonRequest::PlayTrack {
                track_id,
                append,
                next,
                shuffle,
            } => {
                let entries = match self.store.queue_entry_for_track(track_id) {
                    Ok(Some(row)) => vec![row],
                    Ok(None) => Vec::new(),
                    Err(e) => {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                };
                (
                    self.enqueue_and_play(entries, append, next, shuffle).await,
                    false,
                )
            }
            DaemonRequest::PreviewFile { path } => {
                if !path.is_file() {
                    return (
                        DaemonResponse::Err {
                            message: format!("preview file not found: {}", path.display()),
                        },
                        false,
                    );
                }
                if let Some(active) = &mut self.active_listen {
                    active.pause();
                }
                if let Err(e) = self.backend.load_file(&path, 0).await {
                    return (
                        DaemonResponse::Err {
                            message: format!("preview failed: {e}"),
                        },
                        false,
                    );
                }
                self.loaded_in_backend = false;
                if self.state == PlaybackStatusKind::Playing {
                    self.state = PlaybackStatusKind::Paused;
                    self.persist();
                    self.publish_state();
                }
                (self.ok_response(None), false)
            }
            DaemonRequest::PlayIndex { index } => {
                if self.queue.jump(index).is_none() {
                    return (
                        DaemonResponse::Err {
                            message: format!(
                                "queue index {index} out of range (len {})",
                                self.queue.len()
                            ),
                        },
                        false,
                    );
                }
                match self.load_current(0).await {
                    Ok(()) => (
                        DaemonResponse::Ok {
                            snapshot: Box::new(self.snapshot()),
                            queue: None,
                        },
                        false,
                    ),
                    Err(message) => (DaemonResponse::Err { message }, false),
                }
            }
            DaemonRequest::Pause => match self.state {
                PlaybackStatusKind::Playing => {
                    let pos = self.current_position_ms();
                    if let Err(e) = self.backend.set_paused(true).await {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                    self.state = PlaybackStatusKind::Paused;
                    self.position_ms = pos;
                    self.anchor_unix_ms = unix_now_ms();
                    if let Some(active) = &mut self.active_listen {
                        active.pause();
                    }
                    self.persist();
                    self.publish_state();
                    (
                        DaemonResponse::Ok {
                            snapshot: Box::new(self.snapshot()),
                            queue: None,
                        },
                        false,
                    )
                }
                PlaybackStatusKind::Paused | PlaybackStatusKind::Stopped => {
                    (self.resume_or_start().await, false)
                }
            },
            DaemonRequest::Resume => (self.resume_or_start().await, false),
            DaemonRequest::Stop => {
                let _ = self.backend.stop().await;
                self.flush_listen();
                self.state = PlaybackStatusKind::Stopped;
                self.position_ms = 0;
                self.anchor_unix_ms = unix_now_ms();
                self.loaded_in_backend = false;
                self.persist();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::Next => {
                if self.queue.advance(false).is_some() {
                    match self.load_current(0).await {
                        Ok(()) => (
                            DaemonResponse::Ok {
                                snapshot: Box::new(self.snapshot()),
                                queue: None,
                            },
                            false,
                        ),
                        Err(message) => (DaemonResponse::Err { message }, false),
                    }
                } else {
                    let _ = self.backend.stop().await;
                    self.flush_listen();
                    self.state = PlaybackStatusKind::Stopped;
                    self.position_ms = 0;
                    self.anchor_unix_ms = unix_now_ms();
                    self.loaded_in_backend = false;
                    self.persist();
                    self.publish_state();
                    (
                        DaemonResponse::Ok {
                            snapshot: Box::new(self.snapshot()),
                            queue: None,
                        },
                        false,
                    )
                }
            }
            DaemonRequest::Prev => {
                let pos = self.current_position_ms();
                if self.loaded_in_backend && pos > PREV_RESTART_THRESHOLD_MS {
                    if let Err(e) = self.backend.seek_ms(0).await {
                        return (
                            DaemonResponse::Err {
                                message: e.to_string(),
                            },
                            false,
                        );
                    }
                    self.position_ms = 0;
                    self.anchor_unix_ms = unix_now_ms();
                    self.persist();
                    self.publish_state();
                    return (
                        DaemonResponse::Ok {
                            snapshot: Box::new(self.snapshot()),
                            queue: None,
                        },
                        false,
                    );
                }
                if self.queue.retreat().is_some() {
                    match self.load_current(0).await {
                        Ok(()) => (
                            DaemonResponse::Ok {
                                snapshot: Box::new(self.snapshot()),
                                queue: None,
                            },
                            false,
                        ),
                        Err(message) => (DaemonResponse::Err { message }, false),
                    }
                } else {
                    (
                        DaemonResponse::Ok {
                            snapshot: Box::new(self.snapshot()),
                            queue: None,
                        },
                        false,
                    )
                }
            }
            DaemonRequest::Seek { position_ms } => {
                let clamped = match self.queue.current() {
                    Some(c) if c.length_ms > 0 => position_ms.min(c.length_ms),
                    _ => position_ms,
                };
                if self.loaded_in_backend
                    && let Err(e) = self.backend.seek_ms(clamped).await
                {
                    return (
                        DaemonResponse::Err {
                            message: e.to_string(),
                        },
                        false,
                    );
                }
                self.position_ms = clamped;
                self.anchor_unix_ms = unix_now_ms();
                self.persist();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::SeekRelative { delta_ms } => {
                let cur = self.current_position_ms() as i64;
                let target = (cur + delta_ms).max(0) as u64;
                Box::pin(self.handle_request(DaemonRequest::Seek {
                    position_ms: target,
                }))
                .await
            }
            DaemonRequest::SetVolume { volume } => {
                let clamped = volume.clamp(0.0, 1.0);
                if let Err(e) = self.backend.set_volume(clamped).await {
                    return (
                        DaemonResponse::Err {
                            message: e.to_string(),
                        },
                        false,
                    );
                }
                self.volume = clamped;
                self.persist();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::SetRepeat { mode } => {
                self.queue.repeat = mode;
                self.persist();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::Shuffle => {
                self.queue.shuffle_work_aware(unix_now_ms());
                self.persist();
                self.publish_queue_changed();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::ClearQueue => {
                let _ = self.backend.stop().await;
                self.flush_listen();
                self.queue.clear();
                self.state = PlaybackStatusKind::Stopped;
                self.position_ms = 0;
                self.anchor_unix_ms = unix_now_ms();
                self.loaded_in_backend = false;
                self.persist();
                self.publish_queue_changed();
                self.publish_state();
                (self.ok_response(None), false)
            }
            DaemonRequest::Remove { index } => (self.remove_entry(index).await, false),
            DaemonRequest::Move { from, to } => (self.move_entry(from, to), false),
            DaemonRequest::Subscribe => (self.ok_response(None), false),
            DaemonRequest::Shutdown => {
                self.flush_listen();
                self.persist();
                self.backend.shutdown().await;
                (self.ok_response(None), true)
            }
        }
    }

    /// Removes a queue entry. Taking out the current one replaces what plays: playback moves on to
    /// the next entry and stops when there is none; a paused or stopped queue keeps the next entry
    /// waiting at its start.
    async fn remove_entry(&mut self, index: usize) -> DaemonResponse {
        let Some(removed) = self.queue.remove(index) else {
            return DaemonResponse::Err {
                message: format!(
                    "no queue entry at position {} (the queue has {})",
                    index + 1,
                    self.queue.len()
                ),
            };
        };
        let mut failure = None;
        if removed.was_current {
            let was_playing = self.state == PlaybackStatusKind::Playing;
            let _ = self.backend.stop().await;
            self.flush_listen();
            self.loaded_in_backend = false;
            self.position_ms = 0;
            self.anchor_unix_ms = unix_now_ms();
            match self.queue.cursor {
                None => self.state = PlaybackStatusKind::Stopped,
                Some(_) if was_playing => {
                    if let Err(message) = self.load_current(0).await {
                        self.state = PlaybackStatusKind::Stopped;
                        failure = Some(message);
                    }
                }
                Some(_) => {}
            }
        }
        self.persist();
        self.publish_queue_changed();
        self.publish_state();
        match failure {
            Some(message) => DaemonResponse::Err { message },
            None => self.ok_response(None),
        }
    }

    fn move_entry(&mut self, from: usize, to: usize) -> DaemonResponse {
        if !self.queue.move_entry(from, to) {
            return DaemonResponse::Err {
                message: format!(
                    "cannot move queue position {} to {} (the queue has {})",
                    from + 1,
                    to + 1,
                    self.queue.len()
                ),
            };
        }
        self.persist();
        self.publish_queue_changed();
        self.publish_state();
        self.ok_response(None)
    }

    async fn enqueue_and_play(
        &mut self,
        mut entries: Vec<QueueEntry>,
        append: bool,
        next: bool,
        shuffle: bool,
    ) -> DaemonResponse {
        if entries.is_empty() {
            return DaemonResponse::Err {
                message: "no matching tracks to play".to_string(),
            };
        }

        if append {
            let was_empty = self.queue.is_empty();
            self.queue.append(entries);
            if shuffle {
                self.queue.shuffle_work_aware(unix_now_ms());
            }
            self.persist();
            self.publish_queue_changed();
            if was_empty && let Err(msg) = self.load_current(0).await {
                return DaemonResponse::Err { message: msg };
            }
        } else if next {
            let was_empty = self.queue.is_empty();
            self.queue.insert_next(entries);
            self.persist();
            self.publish_queue_changed();
            if was_empty && let Err(msg) = self.load_current(0).await {
                return DaemonResponse::Err { message: msg };
            }
        } else {
            if shuffle {
                let mut tmp = Queue::default();
                tmp.replace(entries);
                tmp.cursor = None;
                tmp.shuffle_work_aware(unix_now_ms());
                entries = tmp.entries;
            }
            self.queue.replace(entries);
            self.publish_queue_changed();
            if let Err(msg) = self.load_current(0).await {
                return DaemonResponse::Err { message: msg };
            }
        }
        self.ok_response(None)
    }

    async fn resume_or_start(&mut self) -> DaemonResponse {
        if self.queue.is_empty() {
            return DaemonResponse::Err {
                message: "queue is empty".to_string(),
            };
        }
        if self.loaded_in_backend {
            if let Err(e) = self.backend.set_paused(false).await {
                return DaemonResponse::Err {
                    message: e.to_string(),
                };
            }
            self.state = PlaybackStatusKind::Playing;
            self.anchor_unix_ms = unix_now_ms();
            if let Some(active) = &mut self.active_listen {
                active.resume();
            }
            self.persist();
            self.publish_state();
            return self.ok_response(None);
        }

        let start_ms = self.position_ms;
        if self.queue.cursor.is_none() {
            self.queue.cursor = Some(0);
        }
        match self.load_current(start_ms).await {
            Ok(()) => self.ok_response(None),
            Err(message) => DaemonResponse::Err { message },
        }
    }

    async fn handle_backend_event(&mut self, ev: BackendEvent) {
        match ev {
            BackendEvent::PositionMs(ms) => {
                if !self.loaded_in_backend {
                    return;
                }
                let drift = self.position_ms.abs_diff(ms);
                self.position_ms = ms;
                self.anchor_unix_ms = unix_now_ms();
                if let Ok(mut guard) = self.shared_snapshot.write() {
                    guard.position_ms = ms;
                    guard.anchor_unix_ms = self.anchor_unix_ms;
                }
                // Re-broadcast anchor if position jumped materially (e.g. external seek).
                if drift >= 2_500 {
                    self.publish_state();
                }
            }
            BackendEvent::Paused(paused) => {
                let desired = if paused {
                    PlaybackStatusKind::Paused
                } else {
                    PlaybackStatusKind::Playing
                };
                if self.loaded_in_backend && self.state != desired {
                    self.state = desired;
                    self.anchor_unix_ms = unix_now_ms();
                    if let Some(active) = &mut self.active_listen {
                        if paused {
                            active.pause();
                        } else {
                            active.resume();
                        }
                    }
                    self.persist();
                    self.publish_state();
                }
            }
            BackendEvent::TrackEnded => {
                if !self.loaded_in_backend {
                    return;
                }
                if self.queue.advance(true).is_some() {
                    if let Err(err) = self.load_current(0).await {
                        let _ = self.event_tx.send(DaemonEvent::Error { message: err });
                        self.state = PlaybackStatusKind::Stopped;
                        self.loaded_in_backend = false;
                        self.publish_state();
                    }
                } else {
                    self.flush_listen();
                    self.state = PlaybackStatusKind::Stopped;
                    self.position_ms = 0;
                    self.anchor_unix_ms = unix_now_ms();
                    self.loaded_in_backend = false;
                    self.persist();
                    self.publish_state();
                }
            }
            BackendEvent::Error(message) => {
                let _ = self.event_tx.send(DaemonEvent::Error { message });
            }
        }
    }
}

pub async fn run_daemon(
    config: Config,
    paths: AppPaths,
    opts: DaemonOptions,
) -> Result<(), DaemonError> {
    if let Some(parent) = paths.socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if paths.socket_path.exists() {
        if UnixStream::connect(&paths.socket_path).await.is_ok() {
            return Err(DaemonError::AlreadyRunning(paths.socket_path));
        }
        let _ = std::fs::remove_file(&paths.socket_path);
    }

    let listener = UnixListener::bind(&paths.socket_path)?;
    let store = Store::open(&paths.database_file)?;
    let (event_tx, _) = broadcast::channel::<DaemonEvent>(128);
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<EngineMsg>();

    let (backend_ev_tx, mut backend_ev_rx) = mpsc::unbounded_channel::<BackendEvent>();
    let backend: Box<dyn AudioBackend> = if opts.null_backend {
        Box::new(NullBackend::new())
    } else {
        let mpv_sock = paths.socket_path.with_extension("mpv.sock");
        Box::new(MpvBackend::new(mpv_sock, backend_ev_tx))
    };

    // Forward backend events into the main actor channel.
    let fwd_tx = msg_tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = backend_ev_rx.recv().await {
            if fwd_tx.send(EngineMsg::Backend(ev)).is_err() {
                break;
            }
        }
    });

    // Restore persisted queue and resume position without opening mpv yet.
    let mut queue = Queue::default();
    let mut state = PlaybackStatusKind::Stopped;
    let mut position_ms = 0u64;
    let mut volume = 1.0f64;

    if let Some(saved) = store.load_playback_state()? {
        if let Ok(entries) = serde_json::from_str::<Vec<QueueEntry>>(&saved.queue_json) {
            queue.entries = entries;
        }
        if let Some(cur) = saved.cursor
            && cur < queue.entries.len()
        {
            queue.cursor = Some(cur);
            state = PlaybackStatusKind::Paused;
            position_ms = saved.position_ms;
        }
        queue.repeat = saved.repeat_mode.parse().unwrap_or(RepeatMode::Off);
        volume = saved.volume.clamp(0.0, 1.0);
    }

    let initial_snapshot = PlaybackSnapshot {
        state,
        current: queue.current().cloned(),
        cursor: queue.cursor,
        queue_len: queue.len(),
        position_ms,
        anchor_unix_ms: unix_now_ms(),
        volume,
        repeat: queue.repeat,
        backend: backend.name().to_string(),
    };
    let shared_snapshot = Arc::new(RwLock::new(initial_snapshot));

    #[cfg(target_os = "linux")]
    if config.playback.mpris && opts.enable_mpris {
        let mpris_snap = shared_snapshot.clone();
        let mpris_root = config.library.root.clone();
        let mpris_ev_rx = event_tx.subscribe();
        let (mpris_cmd_tx, mut mpris_cmd_rx) = mpsc::unbounded_channel::<DaemonRequest>();
        let actor_tx = msg_tx.clone();
        tokio::spawn(async move {
            while let Some(req) = mpris_cmd_rx.recv().await {
                if actor_tx.send(EngineMsg::FireAndForget(req)).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            crate::player::mpris::run_mpris_bridge(
                mpris_snap,
                mpris_root,
                mpris_cmd_tx,
                mpris_ev_rx,
            )
            .await;
        });
    }

    let mut engine = DaemonEngine {
        root: config.library.root.clone(),
        config,
        store,
        queue,
        state,
        position_ms,
        anchor_unix_ms: unix_now_ms(),
        volume,
        loaded_in_backend: false,
        active_listen: None,
        backend,
        event_tx: event_tx.clone(),
        shared_snapshot: shared_snapshot.clone(),
    };

    // Accept Unix socket client connections.
    let accept_tx = msg_tx.clone();
    let accept_events = event_tx.clone();
    let accept_snap = shared_snapshot.clone();
    let accept_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = accept_tx.clone();
            let ev = accept_events.clone();
            let snap = accept_snap.clone();
            tokio::spawn(async move {
                handle_client_connection(stream, tx, ev, snap).await;
            });
        }
    });

    // Listen for SIGINT / SIGTERM to checkpoint cleanly.
    let sig_tx = msg_tx.clone();
    tokio::spawn(async move {
        wait_shutdown_signal().await;
        let _ = sig_tx.send(EngineMsg::ShutdownSignal);
    });

    let mut checkpoint_tick = tokio::time::interval(Duration::from_secs(15));
    checkpoint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            msg = msg_rx.recv() => {
                match msg {
                    Some(EngineMsg::Request { req, reply }) => {
                        let (resp, shutdown) = engine.handle_request(req).await;
                        let _ = reply.send(resp);
                        if shutdown {
                            break;
                        }
                    }
                    Some(EngineMsg::FireAndForget(req)) => {
                        let (_, shutdown) = engine.handle_request(req).await;
                        if shutdown {
                            break;
                        }
                    }
                    Some(EngineMsg::Backend(ev)) => {
                        engine.handle_backend_event(ev).await;
                    }
                    Some(EngineMsg::ShutdownSignal) | None => {
                        engine.flush_listen();
                        engine.persist();
                        engine.backend.shutdown().await;
                        break;
                    }
                }
            }
            _ = checkpoint_tick.tick() => {
                if engine.state == PlaybackStatusKind::Playing {
                    engine.persist();
                }
            }
        }
    }

    accept_handle.abort();
    let _ = std::fs::remove_file(&paths.socket_path);
    Ok(())
}

async fn handle_client_connection(
    stream: UnixStream,
    msg_tx: mpsc::UnboundedSender<EngineMsg>,
    event_tx: broadcast::Sender<DaemonEvent>,
    shared_snapshot: Arc<RwLock<PlaybackSnapshot>>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let req: DaemonRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err = DaemonResponse::Err {
                    message: format!("invalid request JSON: {e}"),
                };
                if write_json_line(&mut write_half, &err).await.is_err() {
                    break;
                }
                continue;
            }
        };

        if matches!(req, DaemonRequest::Subscribe) {
            let mut rx = event_tx.subscribe();
            let initial = shared_snapshot
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            if write_json_line(
                &mut write_half,
                &DaemonEvent::State {
                    snapshot: Box::new(initial),
                },
            )
            .await
            .is_err()
            {
                return;
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if write_json_line(&mut write_half, &ev).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        if msg_tx
            .send(EngineMsg::Request {
                req,
                reply: reply_tx,
            })
            .is_err()
        {
            break;
        }
        let resp = match reply_rx.await {
            Ok(r) => r,
            Err(_) => DaemonResponse::Err {
                message: "daemon shutting down".to_string(),
            },
        };
        if write_json_line(&mut write_half, &resp).await.is_err() {
            break;
        }
    }
}

async fn write_json_line<T: Serialize>(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    value: &T,
) -> std::io::Result<()> {
    let mut s = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    s.push('\n');
    writer.write_all(s.as_bytes()).await?;
    writer.flush().await
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Connects to the running daemon (auto-spawning it on demand when not running) and sends one request.
pub async fn send_request(
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
    req: &DaemonRequest,
) -> Result<DaemonResponse, DaemonError> {
    let stream = connect_or_spawn(socket_path, spawn_ctx).await?;
    let (read_half, mut write_half) = stream.into_split();
    write_json_line(&mut write_half, req).await?;

    let mut lines = BufReader::new(read_half).lines();
    let Some(line) = lines.next_line().await? else {
        return Err(DaemonError::Protocol(
            "daemon closed connection before replying".to_string(),
        ));
    };
    let resp: DaemonResponse = serde_json::from_str(&line)
        .map_err(|e| DaemonError::Protocol(format!("malformed daemon response: {e}")))?;
    Ok(resp)
}

/// Connects to the daemon (auto-spawning if needed) and streams NDJSON `DaemonEvent` lines until EOF.
pub async fn subscribe_events(
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
    on_event: impl FnMut(DaemonEvent) -> Result<(), std::io::Error>,
) -> Result<(), DaemonError> {
    let stream = connect_or_spawn(socket_path, spawn_ctx).await?;
    stream_events(stream, on_event).await
}

/// Like [`subscribe_events`] for a daemon that is already running: it fails at once instead of
/// starting one, so a long-lived client can keep retrying without resurrecting a daemon that was
/// stopped on purpose.
pub async fn subscribe_events_attached(
    socket_path: &Path,
    on_event: impl FnMut(DaemonEvent) -> Result<(), std::io::Error>,
) -> Result<(), DaemonError> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| DaemonError::Connect(socket_path.to_path_buf(), e.to_string()))?;
    stream_events(stream, on_event).await
}

async fn stream_events(
    stream: UnixStream,
    mut on_event: impl FnMut(DaemonEvent) -> Result<(), std::io::Error>,
) -> Result<(), DaemonError> {
    let (read_half, mut write_half) = stream.into_split();
    write_json_line(&mut write_half, &DaemonRequest::Subscribe).await?;

    let mut lines = BufReader::new(read_half).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let ev: DaemonEvent = serde_json::from_str(&line)
            .map_err(|e| DaemonError::Protocol(format!("malformed event JSON: {e}")))?;
        on_event(ev)?;
    }
    Ok(())
}

async fn connect_or_spawn(
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
) -> Result<UnixStream, DaemonError> {
    if let Ok(stream) = UnixStream::connect(socket_path).await {
        return Ok(stream);
    }

    let exe = std::env::current_exe().map_err(|e| {
        DaemonError::Connect(socket_path.to_path_buf(), format!("current_exe: {e}"))
    })?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(cfg) = &spawn_ctx.config {
        cmd.arg("--config").arg(cfg);
    }
    if let Some(db) = &spawn_ctx.db {
        cmd.arg("--db").arg(db);
    }
    if let Some(root) = &spawn_ctx.root {
        cmd.arg("--root").arg(root);
    }
    cmd.arg("--socket").arg(socket_path);
    cmd.arg("daemon");
    if spawn_ctx.null_backend {
        cmd.arg("--null-backend");
    }
    if spawn_ctx.no_mpris {
        cmd.arg("--no-mpris");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().map_err(|e| {
        DaemonError::Connect(
            socket_path.to_path_buf(),
            format!("failed to auto-start daemon: {e}"),
        )
    })?;

    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(stream) = UnixStream::connect(socket_path).await {
            return Ok(stream);
        }
    }

    Err(DaemonError::Connect(
        socket_path.to_path_buf(),
        "timed out waiting for auto-started daemon".to_string(),
    ))
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
