//! The player daemon: the process that plays. It owns the queue and the
//! audio engine, so playback outlasts the pane that started it. The browser
//! starts one when asked to play; it ends once nothing is loaded and nobody
//! has asked it anything for a while.
//!
//! One thread owns the state. The control socket's threads and the audio
//! thread reach it through a channel of [`Event`]s.

use std::{
    path::Path,
    sync::mpsc::{self, Sender},
    time::Duration,
};

use anyhow::Result;

use crate::{
    control::{self, Loaded, Playback, Request, Status},
    library::{Library, Track},
    paths,
    player::Engine,
};

/// The setting holding the volume, in percent.
const VOLUME: &str = "volume";

/// Past this position, "previous" restarts the track instead.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// How long the daemon waits for a request while nothing is loaded.
const LINGER: Duration = Duration::from_secs(5);

/// What reaches the daemon's loop from other threads.
enum Event {
    /// A request on the control socket, and where its status lines go.
    Request(Request, Sender<Status>),
    /// The file loaded at this engine generation played to its end.
    Ended(u64),
}

/// The track that is loaded, and where it sits in the queue.
struct Now {
    index: usize,
    track: Track,
}

/// The daemon's state.
struct Player {
    library: Library,
    engine: Engine,
    /// The ids of the tracks to play, in order.
    queue: Vec<i64>,
    now: Option<Now>,
    /// Who gets a status line after every playback change.
    subscribers: Vec<Sender<Status>>,
}

impl Player {
    /// Plays the queue from `index`, skipping what cannot be played; with
    /// nothing left to play, playback stops. Fails with the reason for the
    /// last skip, having done the rest.
    fn start(&mut self, index: usize) -> Result<()> {
        let mut skipped = Ok(());
        for index in index..self.queue.len() {
            // A scan may have forgotten the track since it was queued.
            let Some(track) = self.library.track(self.queue[index])? else {
                continue;
            };
            match self.engine.load(Path::new(&track.path)) {
                Ok(()) => {
                    self.now = Some(Now { index, track });
                    return skipped;
                }
                Err(e) => skipped = Err(e),
            }
        }
        self.stop();
        skipped
    }

    /// Unloads the track and forgets the queue.
    fn stop(&mut self) {
        self.engine.stop();
        self.queue.clear();
        self.now = None;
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
                Ok(())
            }
            Request::Next => self.next(),
            Request::Prev => self.prev(),
            Request::Seek { ms } => self.engine.seek(Duration::from_millis(ms)),
            Request::Volume { by } => self.turn_volume(by),
            Request::Stop => {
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
        if self.engine.paused() {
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
        }
    }

    /// Sends `status` to the subscribers, and drops those that went away.
    fn publish(&mut self, status: &Status) {
        self.subscribers
            .retain(|subscriber| subscriber.send(status.clone()).is_ok());
    }

    /// Applies `event` and tells whoever is to hear of it.
    fn handle(&mut self, event: Event) {
        match event {
            Event::Request(request, reply) => {
                let subscribes = matches!(request, Request::Subscribe);
                let changes = !matches!(request, Request::Status | Request::Subscribe);
                let result = self.apply(request);
                let status = self.status(result);
                if changes {
                    self.publish(&status);
                }
                if reply.send(status).is_ok() && subscribes {
                    self.subscribers.push(reply);
                }
            }
            // A report about a file that was replaced since is stale.
            Event::Ended(generation) if generation == self.engine.generation() => {
                let result = self.next();
                let status = self.status(result);
                self.publish(&status);
            }
            Event::Ended(_) => {}
        }
    }
}

/// Runs the daemon: until nothing is loaded and no request has come for a
/// while.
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
    let _server = control::serve(move |request, reply| {
        let _ = tx.send(Event::Request(request, reply));
    })?;
    let mut player = Player {
        library,
        engine,
        queue: Vec::new(),
        now: None,
        subscribers: Vec::new(),
    };
    loop {
        let event = if player.now.is_some() {
            events.recv().ok()
        } else {
            events.recv_timeout(LINGER).ok()
        };
        let Some(event) = event else {
            return Ok(());
        };
        player.handle(event);
    }
}
