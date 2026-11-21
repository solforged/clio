//! The control socket: how `clio ctl`, `clio watch` and the Tern plugin reach
//! the running player.
//!
//! A client connects, writes one JSON request line and reads JSON status
//! lines back: one for a command, one per playback change after `subscribe`.

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc::{self, Sender},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths;

/// What a status line says when no player answers.
const STOPPED: &str = r#"{"state":"stopped"}"#;

/// A request line: `{"cmd":"toggle"}`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    /// Pause or resume.
    Toggle,
    /// Play the next track of the queue.
    Next,
    /// Restart the track, or play the previous one.
    Prev,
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
            "status" => Self::Status,
            _ => return None,
        })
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
/// connection's thread, with the sender of its reply lines: the connection
/// closes when the sender is dropped.
pub fn serve(handle: impl Fn(Request, Sender<String>) + Send + Sync + 'static) -> Result<Server> {
    let path = paths::socket()?;
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(&path).is_ok() {
                bail!("clio is already running; its pane has the player");
            }
            // A player that died left its socket behind.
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

/// Reads one request from `stream` and writes its replies.
fn answer(mut stream: UnixStream, handle: &impl Fn(Request, Sender<String>)) -> io::Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let request = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(e) => return writeln!(stream, "{}", serde_json::json!({ "error": e.to_string() })),
    };
    let (tx, rx) = mpsc::channel();
    handle(request, tx);
    for reply in rx {
        writeln!(stream, "{reply}")?;
    }
    Ok(())
}

/// Sends `request` to the running player.
fn connect(request: Request) -> Result<BufReader<UnixStream>> {
    let mut stream = UnixStream::connect(paths::socket()?).context("clio is not running")?;
    writeln!(stream, "{}", serde_json::to_string(&request)?)?;
    Ok(BufReader::new(stream))
}

/// Sends `request` to the running player and returns its status line.
pub fn request(request: Request) -> Result<String> {
    let mut reply = String::new();
    connect(request)?.read_line(&mut reply)?;
    Ok(reply.trim_end().to_owned())
}

/// Prints a status line for every playback change, until stdin closes: a
/// supervisor that goes away takes the watch with it. While no player runs
/// it says `stopped` and keeps looking for one.
pub fn watch() -> Result<()> {
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        std::process::exit(0);
    });
    let mut out = io::stdout().lock();
    let mut last = String::new();
    let mut say = |line: &str| -> io::Result<()> {
        if line != last {
            writeln!(out, "{line}")?;
            out.flush()?;
            line.clone_into(&mut last);
        }
        Ok(())
    };
    loop {
        if let Ok(player) = connect(Request::Subscribe) {
            for line in player.lines() {
                say(&line?)?;
            }
        }
        say(STOPPED)?;
        thread::sleep(Duration::from_secs(1));
    }
}
