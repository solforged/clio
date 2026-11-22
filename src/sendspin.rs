//! The daemon as a Sendspin player. Sendspin is how Music Assistant sends
//! audio to a player: the player connects and stays, the server streams what
//! it is told to play there, and says where in the track it is.
//!
//! The connection is the `syncspin-client` crate's, which runs on Tokio. One
//! thread here runs it; the rest of clio stays as it was. The crate hands
//! over each chunk of audio shortly before it is due, and [`Output`] passes
//! it on to the audio engine's [`Feed`].
//!
//! The player is named by a key of its own, made on the first run and kept
//! beside the database, as a pairing with a server would be. Music Assistant
//! lets a player it is not paired with play as a guest.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use syncspin_client::{
    AudioFormat, AudioFrame, Client, ClientConfig, ClientHandle, Codec, ControlHandle, Event,
    Identity, Sink, storage::FileStorage,
};
use tokio::runtime;

use crate::{
    paths,
    player::{self, Feed, Stream},
};

/// What the server calls this player until its user renames it there.
const NAME: &str = "clio";

/// What the server did, for the daemon to follow.
pub enum Signal {
    /// A stream began: here is its audio.
    Opened(Stream),
    /// The stream ended: the server paused, moved elsewhere in the track,
    /// went on to another one or ran out of them.
    Closed,
    /// Where the server is in its track, in milliseconds, and whether it
    /// moves on from there.
    At { ms: u64, moving: bool },
    /// The server set the volume, in percent.
    Volume(u8),
    /// The server muted the player, or let it be heard again.
    Muted(bool),
}

/// The connection to the server. It reconnects by itself, and ends when
/// dropped.
pub struct Link {
    /// The player's id at the server: its public key.
    id: String,
    /// Says goodbye to the server when dropped.
    handle: Option<ClientHandle>,
    control: ControlHandle,
    /// Where the connection's tasks run.
    runtime: runtime::Handle,
    thread: Option<JoinHandle<()>>,
    /// Why the connection is down, while it is.
    trouble: Arc<Mutex<Option<String>>>,
}

impl Link {
    /// Connects to the Sendspin server at `address` (`host:port`) as a
    /// player at `volume` percent. `signal` hears what the server does, on
    /// the connection's thread.
    pub fn open(
        address: &str,
        volume: u8,
        signal: impl Fn(Signal) + Send + 'static,
    ) -> Result<Self> {
        let identity = identity()?;
        let id = identity.public_base64();
        let mut config = ClientConfig::new(address, NAME, identity);
        config.storage = Some(Arc::new(FileStorage::new(paths::pairings()?)?));
        config.volume = volume;
        let trouble = Arc::new(Mutex::new(None));
        let heard = Arc::clone(&trouble);
        let (started, start) = mpsc::channel();
        // One thread is enough for one connection.
        let thread = thread::spawn(move || {
            match runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(follow(config, signal, &heard, &started)),
                Err(e) => {
                    let _ = started.send(Err(e.into()));
                }
            }
        });
        let (handle, runtime) = start
            .recv()
            .context("the player's connection did not start")??;
        Ok(Self {
            id,
            control: handle.control(),
            handle: Some(handle),
            runtime,
            thread: Some(thread),
            trouble,
        })
    }

    /// The player's id at the server.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// A way for another thread to ask why the connection is down, while it
    /// is.
    pub fn trouble(&self) -> impl Fn() -> Option<String> + Send + 'static {
        let trouble = Arc::clone(&self.trouble);
        move || held(&trouble).clone()
    }

    /// Tells the server that the volume is now `percent`.
    pub fn report_volume(&self, percent: u8) {
        let control = self.control.clone();
        self.runtime.spawn(async move {
            // A server that is away does not hear of it.
            let _ = control.report_volume(percent).await;
        });
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Dropping the handle ends the connection, and with it the thread.
        self.handle = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a new connection hands to the thread that asked for it.
type Started = Result<(ClientHandle, runtime::Handle)>;

/// Connects as `config` says, hands the connection over at `started`, and
/// passes on what the server does until the connection ends: once its
/// handle is dropped.
async fn follow(
    config: ClientConfig,
    signal: impl Fn(Signal),
    trouble: &Mutex<Option<String>>,
    started: &mpsc::Sender<Started>,
) {
    // Where the output leaves the stream it opened for the event loop.
    let opened = Arc::new(Mutex::new(None));
    let output = Output {
        feed: None,
        opened: Arc::clone(&opened),
    };
    let mut events = match Client::connect(config, Box::new(output)).await {
        Ok((handle, events)) => {
            let _ = started.send(Ok((handle, runtime::Handle::current())));
            events
        }
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    while let Some(event) = events.next().await {
        match event {
            // The output has opened the stream by now. Start and end are
            // both told from here, where they come in the server's order.
            Event::StreamStart { .. } => {
                if let Some(stream) = held(&opened).take() {
                    signal(Signal::Opened(stream));
                }
            }
            Event::StreamEnd { .. } => signal(Signal::Closed),
            Event::Track {
                progress_ms: Some(ms),
                playback_speed,
                ..
            } => signal(Signal::At {
                ms,
                moving: playback_speed > 0,
            }),
            Event::Volume {
                muted: Some(muted), ..
            } => signal(Signal::Muted(muted)),
            Event::Volume { applied, .. } => signal(Signal::Volume(applied)),
            Event::Connected { .. } => *held(trouble) = None,
            // The crate tries again by itself; a stream that was open is
            // lost all the same.
            Event::Disconnected { reason, .. } => {
                eprintln!("clio: the Sendspin server: {reason}");
                *held(trouble) = Some(reason);
                signal(Signal::Closed);
            }
            _ => {}
        }
    }
}

/// What `shared` guards, also after a thread died holding it.
fn held<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key that names this player, made and kept on the first run. Only the
/// user may read it: whoever has it can pass for this player.
fn identity() -> Result<Identity> {
    let path = paths::player_key()?;
    let context = || format!("cannot use {}", path.display());
    match fs::read_to_string(&path) {
        Ok(key) => Identity::from_secret_base64(key.trim()).with_context(context),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let identity = Identity::generate();
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| file.write_all(identity.secret_base64().as_bytes()))
                .with_context(context)?;
            Ok(identity)
        }
        Err(e) => Err(e).with_context(context),
    }
}

/// Where the connection writes the audio: the feed of the stream that is
/// open.
struct Output {
    feed: Option<Feed>,
    /// Where the event loop finds the stream a new feed belongs to.
    opened: Arc<Mutex<Option<Stream>>>,
}

impl Sink for Output {
    fn open(&mut self, format: AudioFormat) -> Result<()> {
        // What the crate asks the server for: nothing here decodes.
        ensure!(
            format.codec == Codec::Pcm && format.bit_depth == 16,
            "the server sends {} at {} bits; this player takes 16-bit PCM",
            format.codec,
            format.bit_depth
        );
        let (feed, stream) = player::feed(format.sample_rate, format.channels)?;
        // The stream before this one ends with its feed.
        self.feed = Some(feed);
        *held(&self.opened) = Some(stream);
        Ok(())
    }

    fn write(&mut self, frame: AudioFrame<'_>, _due: Instant) -> Result<()> {
        let AudioFrame::Pcm(pcm) = frame else {
            bail!("the server sends audio this player cannot decode");
        };
        if let Some(feed) = &self.feed {
            feed.write(pcm);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(feed) = &self.feed {
            feed.clear();
        }
        Ok(())
    }

    fn pre_port_delay(&self) -> Duration {
        player::LATENCY
    }
}
