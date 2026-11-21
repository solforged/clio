//! The player daemon: the process that plays. It owns the queue and the
//! audio engine, so playback outlasts the pane that started it. The browser
//! starts one when asked to play; it ends when asked to shut down or once
//! nothing is loaded and nobody has asked it anything for a while.
//!
//! One thread owns the state. The control socket's threads, the audio
//! thread and the downloads reach it through a channel of [`Event`]s. What
//! plays, and what played long enough to count as listened to, it tells the
//! scrobbler's thread.

use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
    time::Duration,
};

use anyhow::Result;

use crate::{
    cache,
    control::{self, Loaded, Playback, Reply, Request, ShutdownReply, Status},
    library::{Library, Track},
    paths,
    player::Engine,
    scrobble::{self, Heard, Notice},
};

/// The setting holding the volume, in percent.
const VOLUME: &str = "volume";

/// Past this position, "previous" restarts the track instead.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// How long the daemon waits for a request while nothing is loaded.
const LINGER: Duration = Duration::from_secs(5);

/// What reaches the daemon's loop from other threads.
enum Event {
    /// A request on the control socket, and where to send its status.
    Request(Request, Reply),
    /// The file loaded at this engine generation played to its end.
    Ended(u64),
    /// The download begun in this turn is over: here is the file, or why
    /// there is none.
    Fetched(u64, Result<PathBuf>),
    /// The scrobbler sent the services what it had: here is what went wrong
    /// with it, if anything did.
    Scrobbled(Option<String>),
}

/// The track that is to play, and where it sits in the queue.
struct Now {
    index: usize,
    track: Track,
    /// Whether the track's file is still on its way from a server.
    loading: bool,
    /// When the track began to play, and for how long it has.
    heard: Heard,
}

/// The daemon's state.
struct Player {
    library: Library,
    engine: Engine,
    /// Where the downloads report.
    events: Sender<Event>,
    /// The ids of the tracks to play, in order.
    queue: Vec<i64>,
    now: Option<Now>,
    /// Counts starts and stops. A download reports with the turn it began
    /// in; once the turn has moved on, nobody waits for it.
    turn: u64,
    /// Who gets a status line after every playback change.
    subscribers: Vec<Sender<Status>>,
    /// Where the scrobbler hears what plays and what was listened to.
    scrobbler: Sender<Notice>,
    /// What went wrong when the scrobbler last sent listens; every status
    /// line says it, until a round goes well.
    trouble: Option<String>,
}

impl Player {
    /// Plays the queue from `index`, skipping what cannot be played; with
    /// nothing left to play, playback stops. A server's track is downloaded
    /// first, and loading until [`Event::Fetched`] plays or skips it. Fails
    /// with the reason for the last skip, having done the rest.
    fn start(&mut self, index: usize) -> Result<()> {
        self.turn += 1;
        self.leave();
        let mut skipped = Ok(());
        for index in index..self.queue.len() {
            // A scan may have forgotten the track since it was queued.
            let Some(track) = self.library.track(self.queue[index])? else {
                continue;
            };
            let loading = match &track.remote_id {
                Some(id) => {
                    self.engine.stop();
                    let (events, turn) = (self.events.clone(), self.turn);
                    let (url, name) = (track.path.clone(), id.clone());
                    thread::spawn(move || {
                        let _ = events.send(Event::Fetched(turn, cache::fetch(&url, &name)));
                    });
                    true
                }
                None => match self.engine.load(Path::new(&track.path)) {
                    Ok(()) => false,
                    Err(e) => {
                        skipped = Err(e);
                        continue;
                    }
                },
            };
            self.now = Some(Now {
                index,
                track,
                loading,
                heard: Heard::default(),
            });
            if !loading {
                self.begun();
                self.prefetch();
            }
            return skipped;
        }
        self.stop();
        skipped
    }

    /// Downloads the track after the loaded one, if a server has it, so that
    /// it starts without a wait. Whatever goes wrong shows when its turn
    /// comes.
    fn prefetch(&self) {
        let next = self
            .now
            .as_ref()
            .and_then(|now| self.queue.get(now.index + 1))
            .and_then(|&id| self.library.track(id).ok().flatten());
        if let Some(Track {
            path,
            remote_id: Some(name),
            ..
        }) = next
        {
            thread::spawn(move || {
                let _ = cache::fetch(&path, &name);
            });
        }
    }

    /// The loaded track began to play: its clock runs, and the scrobbler
    /// hears of it.
    fn begun(&mut self) {
        if let Some(now) = &mut self.now {
            now.heard.run();
            if let Some(listen) = now.heard.listen(&now.track) {
                // A scrobbler that could not start hears nothing.
                let _ = self.scrobbler.send(Notice::Playing(listen));
            }
        }
    }

    /// Leaves the loaded track. The scrobbler hears of it if it played long
    /// enough to count as listened to.
    fn leave(&mut self) {
        let Some(mut now) = self.now.take() else {
            return;
        };
        now.heard.stand();
        if now.heard.counts(&now.track)
            && let Some(listen) = now.heard.listen(&now.track)
        {
            let _ = self.scrobbler.send(Notice::Listened(listen));
        }
    }

    /// Unloads the track and forgets the queue.
    fn stop(&mut self) {
        self.turn += 1;
        self.leave();
        self.engine.stop();
        self.queue.clear();
    }

    /// Plays the next track of the queue; after the last one playback stops.
    fn next(&mut self) -> Result<()> {
        match &self.now {
            Some(now) => self.start(now.index + 1),
            None => Ok(()),
        }
    }

    /// Restarts the track, or plays the previous one when it has just begun.
    fn prev(&mut self) -> Result<()> {
        match &self.now {
            Some(now) if now.index > 0 && self.engine.position() < RESTART_AFTER => {
                self.start(now.index - 1)
            }
            Some(_) => self.engine.seek(Duration::ZERO),
            None => Ok(()),
        }
    }

    /// The volume in percent.
    fn volume(&self) -> u8 {
        (self.engine.volume() * 100.0).round() as u8
    }

    /// Changes the volume by `by` percent and remembers it.
    fn turn_volume(&mut self, by: i8) -> Result<()> {
        let percent = (i16::from(self.volume()) + i16::from(by)).clamp(0, 100);
        self.engine.set_volume(f32::from(percent) / 100.0);
        self.library.set_setting(VOLUME, &percent.to_string())
    }

    /// Does what `request` asks.
    fn apply(&mut self, request: Request) -> Result<()> {
        match request {
            Request::Play { tracks, index } => {
                self.queue = tracks;
                self.start(index)
            }
            Request::Toggle => {
                self.engine.toggle();
                // A track's clock stands while it is paused.
                if let Some(now) = self.now.as_mut().filter(|now| !now.loading) {
                    if self.engine.paused() {
                        now.heard.stand();
                    } else {
                        now.heard.run();
                    }
                }
                Ok(())
            }
            Request::Next => self.next(),
            Request::Prev => self.prev(),
            Request::Seek { ms } => self.engine.seek(Duration::from_millis(ms)),
            Request::Volume { by } => self.turn_volume(by),
            Request::Stop | Request::Shutdown => {
                self.stop();
                Ok(())
            }
            Request::Status | Request::Subscribe => Ok(()),
        }
    }

    /// What the daemon is doing.
    fn playback(&self) -> Playback {
        let Some(now) = &self.now else {
            return Playback::Stopped;
        };
        let loaded = Loaded {
            id: now.track.id,
            title: now.track.title.clone(),
            artist: now.track.artist.clone(),
            album: now.track.album.clone(),
            position_ms: u64::try_from(self.engine.position().as_millis()).unwrap_or(u64::MAX),
            duration_ms: now.track.duration_ms,
            volume: self.volume(),
        };
        if now.loading {
            Playback::Loading(loaded)
        } else if self.engine.paused() {
            Playback::Paused(loaded)
        } else {
            Playback::Playing(loaded)
        }
    }

    /// The status line after something ended with `result`. An error goes
    /// to the log as well.
    fn status(&self, result: Result<()>) -> Status {
        let error = result.err().map(|e| format!("{e:#}"));
        if let Some(error) = &error {
            eprintln!("clio: {error}");
        }
        Status {
            playback: self.playback(),
            error,
            scrobbling: self.trouble.clone(),
        }
    }

    /// Sends `status` to the subscribers, and drops those that went away.
    fn publish(&mut self, status: &Status) {
        self.subscribers
            .retain(|subscriber| subscriber.send(status.clone()).is_ok());
    }

    /// Plays the file a download brought, or skips the track it was for, as
    /// a file that cannot be played is skipped.
    fn fetched(&mut self, file: Result<PathBuf>) -> Result<()> {
        let Some(now) = &mut self.now else {
            return Ok(());
        };
        match file.and_then(|file| self.engine.load(&file)) {
            Ok(()) => {
                now.loading = false;
                self.begun();
                self.prefetch();
                Ok(())
            }
            Err(e) => {
                // The error names a URL or a file of the cache.
                let e = e.context(format!("cannot play {}", now.track.title));
                let next = now.index + 1;
                self.start(next).and(Err(e))
            }
        }
    }

    /// Applies `event` and tells whoever is to hear of it. A shutdown
    /// defers its reply until teardown is complete.
    fn handle(&mut self, event: Event) -> Option<(ShutdownReply, Status)> {
        match event {
            Event::Request(request, reply) => {
                let subscribes = matches!(request, Request::Subscribe);
                let changes = !matches!(request, Request::Status | Request::Subscribe);
                let result = self.apply(request);
                let status = self.status(result);
                if changes {
                    self.publish(&status);
                }
                match reply {
                    Reply::Status(reply) => {
                        if reply.send(status).is_ok() && subscribes {
                            self.subscribers.push(reply);
                        }
                    }
                    Reply::Shutdown(reply) => return Some((reply, status)),
                }
            }
            // A report about a file that was replaced since is stale.
            Event::Ended(generation) if generation == self.engine.generation() => {
                let result = self.next();
                let status = self.status(result);
                self.publish(&status);
            }
            Event::Ended(_) => {}
            // So is a download from a turn that is over; its file stays in
            // the cache.
            Event::Fetched(turn, file) if turn == self.turn => {
                let result = self.fetched(file);
                let status = self.status(result);
                self.publish(&status);
            }
            Event::Fetched(..) => {}
            // What waits for the services has changed, and what went wrong
            // may have: both are for whoever watches to show.
            Event::Scrobbled(trouble) => {
                self.trouble = trouble;
                let status = self.status(Ok(()));
                self.publish(&status);
            }
        }
        None
    }
}

/// Runs the daemon until asked to shut down or it has been idle for a while.
pub fn run() -> Result<()> {
    let library = Library::open(&paths::database()?)?;
    let volume = library
        .setting(VOLUME)?
        .and_then(|v| v.parse::<u8>().ok())
        .map_or(1.0, |percent| f32::from(percent.min(100)) / 100.0);
    let (tx, events) = mpsc::channel();
    let ended = tx.clone();
    let engine = Engine::new(volume, move |generation| {
        let _ = ended.send(Event::Ended(generation));
    });
    let requests = tx.clone();
    let server = control::serve(move |request, reply| {
        let _ = requests.send(Event::Request(request, reply));
    })?;
    let scrobbled = tx.clone();
    let (scrobbler, scrobbling) = scrobble::start(move |trouble| {
        let _ = scrobbled.send(Event::Scrobbled(trouble));
    });
    let mut player = Player {
        library,
        engine,
        events: tx,
        trouble: None,
        queue: Vec::new(),
        now: None,
        turn: 0,
        subscribers: Vec::new(),
        scrobbler,
    };
    let shutdown = loop {
        let event = if player.now.is_some() {
            events.recv().ok()
        } else {
            events.recv_timeout(LINGER).ok()
        };
        let Some(event) = event else {
            break None;
        };
        if let Some(reply) = player.handle(event) {
            break Some(reply);
        }
    };
    // Idle exit frees the socket immediately. On explicit shutdown, keep it
    // until cleanup is complete so a new daemon cannot start during teardown.
    let server = shutdown.is_some().then_some(server);
    drop(events);
    drop(player);
    let _ = scrobbling.join();
    drop(server);
    if let Some((reply, status)) = shutdown {
        let _ = reply.send(&status);
    }
    Ok(())
}
