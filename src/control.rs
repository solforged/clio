//! The control socket: how the browser, `clio ctl`, `clio watch` and the Tern
//! plugin reach the player daemon.
//!
//! A client connects, writes one JSON request line and reads JSON status
//! lines back: one for a command, one per playback change after `subscribe`.

use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths;

/// How long a command's answer may take: an output device that sleeps is
/// slow to open.
const ANSWER: Duration = Duration::from_secs(10);

/// How long a new daemon may take to listen.
const STARTUP: Duration = Duration::from_secs(2);

/// How often a follower looks for a daemon while none runs.
const POLL: Duration = Duration::from_secs(1);

/// A request line: `{"cmd":"toggle"}`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    /// Play these tracks, named by their library ids, from the one at
    /// `index`.
    Play { tracks: Vec<i64>, index: usize },
    /// Pause or resume.
    Toggle,
    /// Play the next track of the queue.
    Next,
    /// Restart the track, or play the previous one.
    Prev,
    /// Move playback to this position in the track.
    Seek { ms: u64 },
    /// Turn the volume by this many percent.
    Volume { by: i8 },
    /// Unload the track and forget the queue.
    Stop,
    /// Stop playback and shut down the daemon.
    Shutdown,
    /// Report the status.
    Status,
    /// Report the status now and after every playback change.
    Subscribe,
}

impl Request {
    /// The request `clio ctl NAME` sends.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "toggle" => Self::Toggle,
            "next" => Self::Next,
            "prev" => Self::Prev,
            "stop" => Self::Stop,
            "status" => Self::Status,
            _ => return None,
        })
    }
}

/// A status line: `{"state":"stopped"}`, or the loaded track's fields beside
/// `"state":"playing"`, `"state":"paused"` or `"state":"loading"`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Status {
    #[serde(flatten)]
    pub playback: Playback,
    /// Why the request failed, or why tracks were skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What went wrong when listens were last sent to the scrobbling
    /// services; gone once they are sent again and it goes well.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrobbling: Option<String>,
}

/// What the player is doing.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Playback {
    /// Nothing is loaded; so it is while no daemon runs.
    #[default]
    Stopped,
    Playing(Loaded),
    Paused(Loaded),
    /// The track comes from a server and is still being downloaded.
    Loading(Loaded),
}

impl Playback {
    /// The loaded track.
    pub const fn loaded(&self) -> Option<&Loaded> {
        match self {
            Self::Stopped => None,
            Self::Playing(loaded) | Self::Paused(loaded) | Self::Loading(loaded) => Some(loaded),
        }
    }
}

/// The loaded track, and where playback was in it when the line was written.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Loaded {
    /// The track's id in the library.
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// The volume, in percent.
    pub volume: u8,
}

/// Where to send the status. A shutdown owns its connection so the daemon
/// can answer directly after teardown, without racing its socket thread.
pub enum Reply {
    Status(Sender<Status>),
    Shutdown(ShutdownReply),
}

pub struct ShutdownReply(UnixStream);

impl ShutdownReply {
    pub fn send(mut self, status: &Status) -> io::Result<()> {
        writeln!(self.0, "{}", serde_json::to_string(status)?)
    }
}

/// The listening socket; dropping it removes the socket file.
pub struct Server {
    path: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Listens on the control socket. Every request reaches `handle` on a
/// connection's thread, with its reply destination.
pub fn serve(handle: impl Fn(Request, Reply) + Send + Sync + 'static) -> Result<Server> {
    let path = paths::socket()?;
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(&path).is_ok() {
                bail!("a daemon is already running");
            }
            // A daemon that died left its socket behind.
            fs::remove_file(&path)?;
            UnixListener::bind(&path)?
        }
        Err(e) => return Err(e).with_context(|| format!("cannot listen on {}", path.display())),
    };
    thread::spawn(move || {
        let handle = &handle;
        thread::scope(|scope| {
            for stream in listener.incoming().flatten() {
                scope.spawn(move || {
                    let _ = answer(stream, handle);
                });
            }
        });
    });
    Ok(Server { path })
}

/// Reads one request from `stream` and writes the status lines it gets.
fn answer(mut stream: UnixStream, handle: &impl Fn(Request, Reply)) -> io::Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let request = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(e) => return writeln!(stream, "{}", serde_json::json!({ "error": e.to_string() })),
    };
    if matches!(request, Request::Shutdown) {
        handle(request, Reply::Shutdown(ShutdownReply(stream)));
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    handle(request, Reply::Status(tx));
    for status in rx {
        writeln!(stream, "{}", serde_json::to_string(&status)?)?;
    }
    Ok(())
}

/// Connects to the daemon.
fn connect() -> Result<UnixStream> {
    UnixStream::connect(paths::socket()?).context("clio is not playing")
}

/// Writes `request` to the daemon.
fn send(stream: &mut UnixStream, request: &Request) -> Result<()> {
    writeln!(stream, "{}", serde_json::to_string(request)?)?;
    Ok(())
}

/// Sends `request` over `stream` and returns the status line that answers
/// it.
fn ask(mut stream: UnixStream, request: &Request) -> Result<Status> {
    // Shutdown waits for teardown, including any outstanding scrobbles.
    if !matches!(request, Request::Shutdown) {
        stream.set_read_timeout(Some(ANSWER))?;
    }
    send(&mut stream, request)?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("the player did not answer")?;
    serde_json::from_str(&line).with_context(|| format!("the player answered {line:?}"))
}

/// Sends `request` to the daemon and returns the status line that answers
/// it. Fails when no daemon runs: then nothing is playing.
pub fn request(request: &Request) -> Result<Status> {
    ask(connect()?, request)
}

/// Shuts down the running daemon, if any, without starting one.
pub fn stop_daemon() -> Result<()> {
    let path = paths::socket()?;
    let stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot connect to {}", path.display())),
    };
    if let Some(error) = ask(stream, &Request::Shutdown)?.error {
        bail!("the daemon did not accept shutdown: {error}");
    }
    Ok(())
}

/// Plays `tracks` from the one at `index`, starting a daemon when none
/// runs.
pub fn play(tracks: Vec<i64>, index: usize) -> Result<Status> {
    let stream = match connect() {
        Ok(stream) => stream,
        Err(_) => {
            let log = launch()?;
            let deadline = Instant::now() + STARTUP;
            loop {
                match connect() {
                    Ok(stream) => break stream,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    Err(_) => bail!("the player did not start; see {}", log.display()),
                }
            }
        }
    };
    ask(stream, &Request::Play { tracks, index })
}

/// Starts a daemon and returns the path of its log. The daemon gets its own
/// process group, which the hangup of a closing pane does not reach.
fn launch() -> Result<PathBuf> {
    let log = paths::log()?;
    let errors = File::create(&log).with_context(|| format!("cannot write {}", log.display()))?;
    let mut daemon = Command::new(env::current_exe()?)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        .process_group(0)
        .spawn()
        .context("cannot start the player")?;
    // A daemon that ends before this process does is reaped here.
    thread::spawn(move || {
        let _ = daemon.wait();
    });
    Ok(log)
}

/// Calls `hear` with the status now and after every playback change, until
/// `hear` fails. While no daemon runs the status is `stopped`, said once,
/// and the follower keeps looking for one.
pub fn follow(mut hear: impl FnMut(Status) -> Result<()>) -> Result<()> {
    // Whether the last status heard was `stopped`.
    let mut stopped = false;
    loop {
        if let Ok(mut stream) = connect()
            && send(&mut stream, &Request::Subscribe).is_ok()
        {
            // The lines end with the daemon.
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let status: Status = serde_json::from_str(&line)
                    .with_context(|| format!("the player said {line:?}"))?;
                stopped = status.playback.loaded().is_none();
                hear(status)?;
            }
        }
        if !stopped {
            stopped = true;
            hear(Status::default())?;
        }
        thread::sleep(POLL);
    }
}

/// Prints a status line for every playback change, until stdin closes: a
/// supervisor that goes away takes the watch with it.
pub fn watch() -> Result<()> {
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        std::process::exit(0);
    });
    let mut out = io::stdout().lock();
    follow(|status| {
        writeln!(out, "{}", serde_json::to_string(&status)?)?;
        out.flush()?;
        Ok(())
    })
}
