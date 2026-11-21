//! Scanning folders into the library: new and changed files are read for
//! their tags, files that vanished are forgotten, and the files the library
//! then has more than once are marked.

use std::{
    borrow::Cow,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use lofty::{
    config::ParseOptions,
    file::FileType,
    prelude::{Accessor, AudioFile, ItemKey, TaggedFileExt},
    probe::Probe,
};
use walkdir::WalkDir;

use crate::{
    counted,
    library::{Library, Scanned},
};

/// The files clio both reads tags from and plays, by extension.
const EXTENSIONS: [&str; 6] = ["flac", "m4a", "mp3", "oga", "ogg", "wav"];

/// Files read between two writes to the database.
const BATCH: usize = 128;

/// How far a scan is.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    /// Files looked at.
    pub done: usize,
    /// Files found.
    pub total: usize,
}

/// What a scan did.
#[derive(Debug, Default)]
pub struct Summary {
    /// Tracks found: audio files, and a server's items.
    pub tracks: usize,
    /// Tracks new to the library.
    pub added: usize,
    /// Files read again because they changed.
    pub updated: usize,
    /// Tracks forgotten because their file, or their server's item, is gone.
    pub removed: usize,
    /// Files that could not be read, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

impl Summary {
    /// The summary in a line.
    pub fn line(&self) -> String {
        let mut line = format!(
            "{}: {} added, {} updated, {} removed",
            counted(self.tracks as u64, "track"),
            self.added,
            self.updated,
            self.removed
        );
        if !self.failed.is_empty() {
            line.push_str(&format!(", {} unreadable", self.failed.len()));
        }
        line
    }
}

/// An audio file found under a root.
struct Found {
    path: PathBuf,
    mtime: i64,
    size: i64,
}

/// Scans `roots` into `library`, calling `progress` after every batch, and
/// marks the copies among the library's files.
pub fn scan(
    library: &mut Library,
    roots: &[PathBuf],
    mut progress: impl FnMut(Progress),
) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut found = Vec::with_capacity(roots.len());
    for root in roots {
        let root =
            fs::canonicalize(root).with_context(|| format!("cannot scan {}", root.display()))?;
        let files = walk(&root, &mut summary);
        summary.tracks += files.len();
        found.push((root, files));
    }
    let mut done = 0;
    progress(Progress {
        done,
        total: summary.tracks,
    });
    for (root, files) in found {
        let root = root
            .to_str()
            .with_context(|| format!("{} is not UTF-8", root.display()))?;
        let mut known = library.known(root)?;
        let mut batch = Vec::with_capacity(BATCH);
        for file in files {
            done += 1;
            let Some(path) = file.path.to_str() else {
                summary.failed.push((file.path, "path is not UTF-8".into()));
                continue;
            };
            let before = known.remove(path);
            if before.is_some_and(|k| k.mtime == file.mtime && k.size == file.size) {
                continue;
            }
            match read(&file.path, path, file.mtime, file.size) {
                Ok(scanned) => {
                    if before.is_some() {
                        summary.updated += 1;
                    } else {
                        summary.added += 1;
                    }
                    batch.push(scanned);
                }
                Err(e) => summary.failed.push((file.path, format!("{e:#}"))),
            }
            if batch.len() == BATCH {
                library.store(&batch)?;
                batch.clear();
                progress(Progress {
                    done,
                    total: summary.tracks,
                });
            }
        }
        library.store(&batch)?;
        // What is left of `known` was not found again.
        let gone: Vec<i64> = known.values().map(|k| k.id).collect();
        library.forget(&gone)?;
        summary.removed += gone.len();
        library.add_root(root)?;
        progress(Progress {
            done,
            total: summary.tracks,
        });
    }
    library.mark_duplicates()?;
    Ok(summary)
}

/// The audio files under `root`, sorted by path; unreadable entries go to
/// `summary.failed`.
fn walk(root: &Path, summary: &mut Summary) -> Vec<Found> {
    let mut files = Vec::new();
    for entry in WalkDir::new(root).sort_by_file_name() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                let path = e.path().unwrap_or(root).to_path_buf();
                summary.failed.push((path, e.to_string()));
                continue;
            }
        };
        let audio = entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    EXTENSIONS
                        .iter()
                        .any(|known| ext.eq_ignore_ascii_case(known))
                });
        if !audio {
            continue;
        }
        match entry.metadata() {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs().cast_signed());
                files.push(Found {
                    path: entry.into_path(),
                    mtime,
                    size: meta.len().cast_signed(),
                });
            }
            Err(e) => summary.failed.push((entry.into_path(), e.to_string())),
        }
    }
    files
}

/// Reads the tags and properties of the file at `path`.
fn read(file: &Path, path: &str, mtime: i64, size: i64) -> Result<Scanned> {
    let tagged = Probe::open(file)?
        .options(ParseOptions::new().read_cover_art(false))
        .read()?;
    let properties = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let text = |value: Option<Cow<str>>| value.map(|v| v.trim().to_owned()).unwrap_or_default();
    let artist = text(tag.and_then(Accessor::artist));
    let album_artist = tag
        .and_then(|t| t.get_string(ItemKey::AlbumArtist))
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map_or_else(|| artist.clone(), str::to_owned);
    let mut title = text(tag.and_then(Accessor::title));
    if title.is_empty() {
        title = file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    Ok(Scanned {
        path: path.to_owned(),
        mtime,
        size,
        title,
        artist,
        album: text(tag.and_then(Accessor::album)),
        album_artist,
        genre: text(tag.and_then(Accessor::genre)),
        year: tag
            .and_then(Accessor::date)
            .map(|date| u32::from(date.year))
            .filter(|year| *year > 0),
        track_no: tag.and_then(Accessor::track).filter(|n| *n > 0),
        disc_no: tag.and_then(Accessor::disk).filter(|n| *n > 0),
        duration_ms: u64::try_from(properties.duration().as_millis())?,
        format: match tagged.file_type() {
            FileType::Flac => "FLAC",
            FileType::Mpeg => "MP3",
            FileType::Mp4 => "MPEG-4",
            FileType::Vorbis => "Ogg Vorbis",
            FileType::Opus => "Opus",
            FileType::Wav => "WAV",
            _ => "Audio",
        },
        bitrate_kbps: properties.audio_bitrate(),
        sample_rate: properties.sample_rate(),
        remote_id: None,
        recording_id: tag
            .and_then(|t| t.get_string(ItemKey::MusicBrainzRecordingId))
            .and_then(mbid),
        favorite: None,
    })
}

/// `text` when it has the shape of a MusicBrainz id,
/// `98255a8c-017a-4bc7-8dd6-1fa36124572b`: a tag may hold anything, and a
/// service refuses a listen whose id has another shape.
fn mbid(text: &str) -> Option<String> {
    let text = text.trim();
    let shaped = text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    shaped.then(|| text.to_ascii_lowercase())
}
