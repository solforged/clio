//! The cache of downloaded tracks. A track that comes from a URL is
//! downloaded whole before it plays, so that it plays and seeks as a file
//! does. The files are kept for the next time, up to a limit.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};

use crate::paths;

/// How much the cache holds before the files used longest ago go.
const LIMIT: u64 = 4 << 30;

/// How long a server may stay silent before a download fails.
const SILENCE: Duration = Duration::from_secs(30);

/// The names of the files being downloaded. A second request for one of
/// them waits for the first instead of downloading it again.
static DOWNLOADING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Signals that a download ended.
static DOWNLOADED: Condvar = Condvar::new();

/// The cache's file `name`, downloaded from `url` unless the cache has it.
pub fn fetch(url: &str, name: &str) -> Result<PathBuf> {
    let dir = paths::cache()?;
    let file = dir.join(name);
    let mut downloading = DOWNLOADING.lock().unwrap_or_else(PoisonError::into_inner);
    while downloading.iter().any(|other| other == name) {
        downloading = DOWNLOADED
            .wait(downloading)
            .unwrap_or_else(PoisonError::into_inner);
    }
    if file.exists() {
        // Used now, so the last to go.
        File::options()
            .append(true)
            .open(&file)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .with_context(|| format!("cannot use {}", file.display()))?;
        return Ok(file);
    }
    downloading.push(name.to_owned());
    drop(downloading);
    let downloaded = download(url, &file);
    DOWNLOADING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|other| other != name);
    DOWNLOADED.notify_all();
    downloaded?;
    // A cache over its limit still has the file.
    if let Err(e) = evict(&dir, &file) {
        eprintln!("clio: {e:#}");
    }
    Ok(file)
}

/// Downloads `url` to `file`, which appears only when it is whole.
fn download(url: &str, file: &Path) -> Result<()> {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(SILENCE))
        .timeout_recv_response(Some(SILENCE))
        .timeout_per_read(Some(SILENCE))
        .build();
    let agent: ureq::Agent = config.into();
    let mut body = agent
        .get(url)
        .call()
        .with_context(|| format!("GET {url}"))?
        .into_body()
        .into_reader();
    let part = file.with_extension("part");
    let written = File::create(&part)
        .and_then(|mut part| io::copy(&mut body, &mut part))
        .and_then(|_| fs::rename(&part, file));
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written.with_context(|| format!("cannot download {url}"))
}

/// Removes the files used longest ago until the cache is within its limit,
/// but never `keep`.
fn evict(dir: &Path, keep: &Path) -> Result<()> {
    let mut files = Vec::new();
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            total += meta.len();
            files.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    files.sort();
    for (_, len, path) in files {
        if total <= LIMIT {
            break;
        }
        if path != keep {
            fs::remove_file(&path).with_context(|| format!("cannot remove {}", path.display()))?;
            total -= len;
        }
    }
    Ok(())
}
