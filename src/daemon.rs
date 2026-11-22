//! The player daemon: the process that plays. It owns the queue and the
//! audio engine, so playback outlasts the pane that started it. The browser
//! starts one when asked to play; it ends when asked to shut down or once
//! nothing is loaded and nobody has asked it anything for a while.
//!
//! One thread owns the state. The control socket's threads, the audio
//! thread, the downloads and the talk with Music Assistant reach it through
//! a channel of [`Event`]s. What plays, and what played long enough to count
//! as listened to, it tells the scrobbler's thread.
//!
//! A track of a Music Assistant server is no file the daemon could get. The
//! daemon asks the server to play it here, and plays the stream the server
//! then sends ([`crate::sendspin`]). Where such a track is, whether it
//! moves, and when it is over is what the server says.

use std::{
    mem,
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};

use crate::{
    cache,
    control::{self, Loaded, Playback, Reply, Request, ShutdownReply, Status},
    library::{Library, Track},
    massistant::MusicAssistant,
    paths,
    player::Engine,
    scrobble::{self, Heard, Notice},
    sendspin::{Link, Signal},
};

/// The setting holding the volume, in percent.
const VOLUME: &str = "volume";

/// Past this position, "previous" restarts the track instead.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// How long the daemon waits for a request while nothing is loaded.
const LINGER: Duration = Duration::from_secs(5);

/// How long Music Assistant may take to send a track's audio once it agreed
/// to play it: a streaming service can be slow to hand it over.
const AUDIO: Duration = Duration::from_secs(30);

/// How near its end a streamed track must be when its stream closes to have
/// played out: the server knows a track's length in whole seconds, and not
/// always the right ones.
const NEAR_END: Duration = Duration::from_secs(2);

/// How long a streamed track must have played for the server's word that it
/// stands at its start to mean that it has played out. Asked to pause in a
/// track's first moments, the server says the same.
const BEGUN: Duration = Duration::from_secs(5);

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
    /// Music Assistant did what it was asked in this turn, or says why not.
    Told(u64, Result<()>),
    /// Music Assistant agreed in this turn to play a track, [`AUDIO`] ago.
    Overdue(u64),
    /// Music Assistant did something on the player the daemon is to it.
    Signal(Signal),
}

/// The track that is to play, and where it sits in the queue.
struct Now {
    index: usize,
    track: Track,
    /// Whether the track's audio is still on its way from a server.
    loading: bool,
    /// When the track began to play, and for how long it has.
    heard: Heard,
    /// The track's stream, when Music Assistant plays it.
    stream: Option<Streamed>,
}

/// What the daemon knows of a track Music Assistant streams to it.
#[derive(Default)]
struct Streamed {
    /// Whether audio is arriving.
    open: bool,
    /// Where in the track the server last said it was, in milliseconds.
    at_ms: u64,
    /// When the server said so, while the track moves on from there.
    since: Option<Instant>,
    /// Whether the server said the track stands at its start: there it puts
    /// a track that has played out.
    spent: bool,
}

impl Streamed {
    /// How far into the track playback is.
    fn position(&self) -> Duration {
        let moved = self.since.map_or(Duration::ZERO, |since| since.elapsed());
        Duration::from_millis(self.at_ms) + moved
    }

    /// The track stands where it is.
    fn stand(&mut self) {
        self.at_ms = u64::try_from(self.position().as_millis()).unwrap_or(u64::MAX);
        self.since = None;
    }
}

/// Something to ask of Music Assistant, about the player the daemon is to it.
type Ask = Box<dyn FnOnce(&MusicAssistant, &str) -> Result<()> + Send>;

/// Music Assistant, from the first of its tracks that is to play.
struct Assistant {
    /// What to ask of it, and in which turn. One thread asks, one thing
    /// after the other, so that the server does them in that order.
    asks: Sender<(u64, Ask)>,
    /// The player the daemon is to it.
    link: Link,
    /// Whether it was asked to play here and not, since, to stop.
    playing: bool,
    /// Whether it muted the player.
    muted: bool,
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
    /// Music Assistant, once one of its tracks was to play.
    assistant: Option<Assistant>,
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
    /// first, or asked of Music Assistant, and loading until its audio is
    /// there or it is skipped. Fails with the reason for the last skip,
    /// having done the rest.
    fn start(&mut self, index: usize) -> Result<()> {
        self.turn += 1;
        self.leave();
        let mut skipped = Ok(());
        for index in index..self.queue.len() {
            // A scan may have forgotten the track since it was queued.
            let Some(track) = self.library.track(self.queue[index])? else {
                continue;
            };
            let streamed = MusicAssistant::has(&track.path);
            let loading = if streamed {
                self.engine.stop();
                if let Err(e) = self.stream(&track.path) {
                    skipped = Err(e);
                    continue;
                }
                true
            } else {
                self.hush();
                match &track.remote_id {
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
                }
            };
            self.now = Some(Now {
                index,
                track,
                loading,
                heard: Heard::default(),
                stream: streamed.then(Streamed::default),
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

    /// Asks Music Assistant to play the track at `path` on the player the
    /// daemon is to it; for the first track, the daemon becomes that player.
    fn stream(&mut self, path: &str) -> Result<()> {
        let assistant = match &mut self.assistant {
            Some(assistant) => assistant,
            None => {
                let api = MusicAssistant::open(&self.library)?
                    .context("no Music Assistant server is connected")?;
                let events = self.events.clone();
                let link = Link::open(&api.players(), self.volume(), move |signal| {
                    let _ = events.send(Event::Signal(signal));
                })?;
                let (asks, asked) = mpsc::channel::<(u64, Ask)>();
                let (events, player) = (self.events.clone(), link.id().to_owned());
                thread::spawn(move || {
                    for (turn, ask) in asked {
                        let _ = events.send(Event::Told(turn, ask(&api, &player)));
                    }
                });
                self.assistant.insert(Assistant {
                    asks,
                    link,
                    playing: false,
                    muted: false,
                })
            }
        };
        assistant.playing = true;
        let trouble = assistant.link.trouble();
        let (path, events, turn) = (path.to_owned(), self.events.clone(), self.turn);
        self.tell(move |api, player| {
            api.play(player, &path, trouble)?;
            thread::spawn(move || {
                thread::sleep(AUDIO);
                let _ = events.send(Event::Overdue(turn));
            });
            Ok(())
        });
        Ok(())
    }

    /// Asks `ask` of Music Assistant; how it went comes back as
    /// [`Event::Told`].
    fn tell(&self, ask: impl FnOnce(&MusicAssistant, &str) -> Result<()> + Send + 'static) {
        if let Some(assistant) = &self.assistant {
            // The thread that asks lives as long as the assistant does.
            let _ = assistant.asks.send((self.turn, Box::new(ask)));
        }
    }

    /// Has Music Assistant stop what it streams here, if it does.
    fn hush(&mut self) {
        if let Some(assistant) = &mut self.assistant
            && mem::take(&mut assistant.playing)
        {
            self.tell(|api, player| {
                // A server that cannot be told sends nothing either.
                let _ = api.pause(player);
                Ok(())
            });
        }
    }

    /// Downloads the track after the loaded one, if a server has it as a
    /// file, so that it starts without a wait. Whatever goes wrong shows
    /// when its turn comes.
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
            && !MusicAssistant::has(&path)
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
        self.hush();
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
            Some(now) if now.index > 0 && self.position() < RESTART_AFTER => {
                self.start(now.index - 1)
            }
            Some(_) => self.seek(Duration::ZERO),
            None => Ok(()),
        }
    }

    /// How far into the loaded track playback is.
    fn position(&self) -> Duration {
        match &self.now {
            Some(Now {
                stream: Some(stream),
                ..
            }) => stream.position(),
            _ => self.engine.position(),
        }
    }

    /// Moves playback to `position` in the loaded track.
    fn seek(&mut self, position: Duration) -> Result<()> {
        let Some(Now {
            stream: Some(stream),
            loading,
            ..
        }) = &mut self.now
        else {
            return self.engine.seek(position);
        };
        // Music Assistant goes on from there, also with a track that stood.
        // Until it says where it is, the track is where it was asked to be.
        if !*loading {
            stream.at_ms = u64::try_from(position.as_millis()).unwrap_or(u64::MAX);
            stream.since = None;
            self.tell(move |api, player| api.seek(player, position));
        }
        Ok(())
    }

    /// Pauses the loaded track, or resumes it.
    fn toggle(&mut self) {
        // What is still on its way has nothing to pause.
        let Some(now) = self.now.as_mut().filter(|now| !now.loading) else {
            return;
        };
        match &now.stream {
            // Music Assistant does it, and its stream ends or begins again:
            // that is when the track's clock stands or runs.
            Some(stream) if stream.open => self.tell(|api, player| api.pause(player)),
            // It goes on where the track stood here. Where the server kept
            // it may be a place in the track before, early in a track.
            Some(stream) => {
                let position = stream.position();
                self.tell(move |api, player| api.seek(player, position));
            }
            None => {
                self.engine.toggle();
                // A track's clock stands while it is paused.
                if self.engine.paused() {
                    now.heard.stand();
                } else {
                    now.heard.run();
                }
            }
        }
    }

    /// The volume in percent.
    fn volume(&self) -> u8 {
        (self.engine.volume() * 100.0).round() as u8
    }

    /// Sets the volume to `percent` and remembers it.
    fn set_volume(&mut self, percent: u8) -> Result<()> {
        self.engine.set_volume(f32::from(percent) / 100.0);
        self.library.set_setting(VOLUME, &percent.to_string())
    }

    /// Changes the volume by `by` percent. Music Assistant hears of it: the
    /// player it knows has a volume, and this is it.
    fn turn_volume(&mut self, by: i8) -> Result<()> {
        let percent = (i16::from(self.volume()) + i16::from(by)).clamp(0, 100) as u8;
        if let Some(assistant) = &self.assistant {
            assistant.link.report_volume(percent);
        }
        self.set_volume(percent)
    }

    /// Does what `request` asks.
    fn apply(&mut self, request: Request) -> Result<()> {
        match request {
            Request::Play { tracks, index } => {
                self.queue = tracks;
                self.start(index)
            }
            Request::Toggle => {
                self.toggle();
                Ok(())
            }
            Request::Next => self.next(),
            Request::Prev => self.prev(),
            Request::Seek { ms } => self.seek(Duration::from_millis(ms)),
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
            position_ms: u64::try_from(self.position().as_millis()).unwrap_or(u64::MAX),
            duration_ms: now.track.duration_ms,
            volume: self.volume(),
        };
        let paused = match &now.stream {
            Some(stream) => !stream.open,
            None => self.engine.paused(),
        };
        if now.loading {
            Playback::Loading(loaded)
        } else if paused {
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

    /// Music Assistant did not do what it was asked. A track it was to play
    /// is skipped, as a file that cannot be played is.
    fn refused(&mut self, e: anyhow::Error) -> Result<()> {
        match &self.now {
            Some(now) if now.loading && now.stream.is_some() => {
                let e = e.context(format!("cannot play {}", now.track.title));
                let next = now.index + 1;
                self.start(next).and(Err(e))
            }
            _ => Err(e),
        }
    }

    /// Follows what Music Assistant did on the player the daemon is to it.
    fn heed(&mut self, signal: Signal) -> Result<()> {
        // The volume is the player's, whatever plays.
        let signal = match signal {
            Signal::Volume(percent) => return self.set_volume(percent),
            Signal::Muted(muted) => {
                if let Some(assistant) = &mut self.assistant {
                    assistant.muted = muted;
                }
                signal
            }
            signal => signal,
        };
        // The rest is about its stream, which is heard only while a track
        // of its is what is loaded here.
        let Some(Now {
            track,
            loading,
            heard,
            stream: Some(stream),
            ..
        }) = &mut self.now
        else {
            return Ok(());
        };
        let length = Duration::from_millis(track.duration_ms);
        let (mut began, mut ran_out) = (false, false);
        match signal {
            Signal::Opened(audio) => {
                let muted = self.assistant.as_ref().is_some_and(|a| a.muted);
                self.engine.stream(audio, muted)?;
                stream.open = true;
                stream.spent = false;
                stream.since = Some(Instant::now());
                heard.run();
                began = mem::take(loading);
            }
            // A connection that keeps failing says so every time. A track
            // that was moving on near its end has played out; one that was
            // put there, to go on from there, has not.
            Signal::Closed if stream.open => {
                let near_end = !length.is_zero() && stream.position() + NEAR_END >= length;
                ran_out = stream.since.is_some() && near_end;
                stream.open = false;
                stream.stand();
                heard.stand();
                self.engine.stop();
            }
            Signal::At {
                ms: 0,
                moving: false,
            } => stream.spent = stream.position() > BEGUN,
            // The server may say that it moves before its audio is here.
            Signal::At { ms, moving } => {
                stream.at_ms = ms;
                stream.since = (moving && stream.open).then(Instant::now);
            }
            Signal::Muted(muted) => self.engine.set_muted(muted),
            Signal::Closed | Signal::Volume(_) => {}
        }
        // A stream closes when the server pauses, too. The track is over
        // when the server says it has played out, or when it ran out.
        let over = !*loading && !stream.open && (stream.spent || ran_out);
        if began {
            self.begun();
            self.prefetch();
        }
        if over { self.next() } else { Ok(()) }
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
            // What Music Assistant was asked in a turn that is over no
            // longer matters.
            Event::Told(turn, Err(e)) if turn == self.turn => {
                let result = self.refused(e);
                let status = self.status(result);
                self.publish(&status);
            }
            Event::Told(..) => {}
            Event::Overdue(turn) if turn == self.turn => {
                let waits = |now: &Now| now.loading && now.stream.is_some();
                if self.now.as_ref().is_some_and(waits) {
                    let result = self.refused(anyhow!("Music Assistant sent no audio"));
                    let status = self.status(result);
                    self.publish(&status);
                }
            }
            Event::Overdue(_) => {}
            Event::Signal(signal) => {
                let result = self.heed(signal);
                // With nothing loaded, nothing a watcher shows has changed.
                if self.now.is_some() || result.is_err() {
                    let status = self.status(result);
                    self.publish(&status);
                }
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
        assistant: None,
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
