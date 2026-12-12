use crate::store::{
    ExistingFile, MovedFile, ScanBatch, ScannedTrack, Store, StoreError, unix_now_secs,
};
use crate::tags::{
    compute_head_hash, cover_priority, into_scanned_track, is_audio_path, read_tags,
};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};
use thiserror::Error;

const UPSERT_CHUNK_SIZE: usize = 512;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("library root is not a directory: {0}")]
    InvalidRoot(PathBuf),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Re-read tags and hashes even when file size and mtime match the store.
    pub full: bool,
    pub clutter: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanFileError {
    pub rel_path: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub root: PathBuf,
    pub scanned_files: usize,
    pub added: usize,
    pub updated: usize,
    pub moved: usize,
    pub unchanged: usize,
    pub restored: usize,
    pub marked_missing: usize,
    pub errors: Vec<ScanFileError>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
struct WalkedAudio {
    rel_path: String,
    abs_path: PathBuf,
    dir_rel: String,
    size_bytes: u64,
    mtime_secs: i64,
}

pub fn scan_library(
    store: &mut Store,
    root: &Path,
    opts: &ScanOptions,
) -> Result<ScanReport, ScanError> {
    let started = Instant::now();
    if !root.is_dir() {
        return Err(ScanError::InvalidRoot(root.to_path_buf()));
    }

    let existing = store.existing_files()?;
    let clutter: HashSet<String> = opts
        .clutter
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();

    let mut audio_files = Vec::new();
    let mut dir_covers: HashMap<String, (u8, String)> = HashMap::new();

    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(false)
        .build();

    for entry in walker.flatten() {
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let abs_path = entry.path();
        if let Some(name) = abs_path.file_name().and_then(|n| n.to_str())
            && clutter.contains(&name.to_ascii_lowercase())
        {
            continue;
        }
        let Ok(rel_os) = abs_path.strip_prefix(root) else {
            continue;
        };
        let rel_path = normalize_rel_path(rel_os);
        let dir_rel = Path::new(&rel_path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        if let Some(prio) = cover_priority(abs_path) {
            let replace = dir_covers
                .get(&dir_rel)
                .is_none_or(|(best_prio, best_path)| {
                    prio < *best_prio || (prio == *best_prio && rel_path < *best_path)
                });
            if replace {
                dir_covers.insert(dir_rel, (prio, rel_path));
            }
            continue;
        }

        if !is_audio_path(abs_path) {
            continue;
        }

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        audio_files.push(WalkedAudio {
            rel_path,
            abs_path: abs_path.to_path_buf(),
            dir_rel,
            size_bytes: meta.len(),
            mtime_secs,
        });
    }

    let scanned_files = audio_files.len();
    let mut seen_paths = HashSet::with_capacity(scanned_files);
    let mut to_read = Vec::new();
    let mut restored_ids = Vec::new();
    let mut unchanged = 0usize;

    for file in audio_files {
        seen_paths.insert(file.rel_path.clone());
        if !opts.full
            && let Some(prev) = existing.get(&file.rel_path)
            && prev.size_bytes == file.size_bytes
            && prev.mtime_secs == file.mtime_secs
        {
            if prev.missing {
                restored_ids.push(prev.id);
            } else {
                unchanged += 1;
            }
            continue;
        }
        to_read.push(file);
    }

    // Read tags and head hashes in parallel across CPU cores.
    let parsed: Vec<Result<ScannedTrack, ScanFileError>> = to_read
        .into_par_iter()
        .map(|file| {
            let hash =
                compute_head_hash(&file.abs_path, file.size_bytes).map_err(|e| ScanFileError {
                    rel_path: file.rel_path.clone(),
                    message: format!("failed to hash file: {e}"),
                })?;
            let tags = read_tags(&file.abs_path).map_err(|e| ScanFileError {
                rel_path: file.rel_path.clone(),
                message: e.message,
            })?;
            let art_path = dir_covers.get(&file.dir_rel).map(|(_, p)| p.clone());
            Ok(into_scanned_track(
                file.rel_path,
                file.size_bytes,
                file.mtime_secs,
                hash,
                art_path,
                tags,
            ))
        })
        .collect();

    let mut errors = Vec::new();
    let mut read_tracks = Vec::new();
    for item in parsed {
        match item {
            Ok(track) => read_tracks.push(track),
            Err(err) => errors.push(err),
        }
    }

    // Identify vanished files and detect unambiguous moves via (head_hash, size_bytes).
    let mut vanished_by_sig: HashMap<(String, u64), Vec<&ExistingFile>> = HashMap::new();
    let mut vanished_ids: HashSet<i64> = HashSet::new();
    for prev in existing.values() {
        if !seen_paths.contains(&prev.rel_path) {
            vanished_ids.insert(prev.id);
            vanished_by_sig
                .entry((prev.head_hash.clone(), prev.size_bytes))
                .or_default()
                .push(prev);
        }
    }

    let mut moves = Vec::new();
    let mut upserts = Vec::new();
    let mut claimed_vanished: HashSet<i64> = HashSet::new();

    for track in read_tracks {
        let is_new_path = !existing.contains_key(&track.rel_path);
        if is_new_path {
            let sig = (track.head_hash.clone(), track.size_bytes);
            if let Some(candidates) = vanished_by_sig.get(&sig)
                && candidates.len() == 1
                && claimed_vanished.insert(candidates[0].id)
            {
                moves.push(MovedFile {
                    track_id: candidates[0].id,
                    new_rel_path: track.rel_path,
                    mtime_secs: track.mtime_secs,
                });
                continue;
            }
        }
        upserts.push(track);
    }

    let mark_missing_ids: Vec<i64> = existing
        .values()
        .filter(|prev| {
            !prev.missing && vanished_ids.contains(&prev.id) && !claimed_vanished.contains(&prev.id)
        })
        .map(|prev| prev.id)
        .collect();

    let now_secs = unix_now_secs();
    let restored = restored_ids.len();

    let mut added = 0usize;
    let mut updated = 0usize;
    let mut moved = 0usize;
    let mut marked_missing = 0usize;

    // Apply moves, restores, and missing marks first.
    if !moves.is_empty() || !restored_ids.is_empty() || !mark_missing_ids.is_empty() {
        let counts = store.apply_scan_batch(
            &ScanBatch {
                upserts: Vec::new(),
                moves,
                mark_missing_ids,
                restored_ids,
            },
            now_secs,
        )?;
        moved += counts.moved;
        marked_missing += counts.marked_missing;
    }

    for chunk in upserts.chunks(UPSERT_CHUNK_SIZE) {
        let counts = store.apply_scan_batch(
            &ScanBatch {
                upserts: chunk.to_vec(),
                ..Default::default()
            },
            now_secs,
        )?;
        added += counts.added;
        updated += counts.updated;
    }

    Ok(ScanReport {
        root: root.to_path_buf(),
        scanned_files,
        added,
        updated,
        moved,
        unchanged,
        restored,
        marked_missing,
        errors,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Query;
    use crate::store::ListOptions;
    use crate::tags::tests::write_minimal_wav;
    use lofty::config::WriteOptions;
    use lofty::prelude::{Accessor, ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use std::fs;
    use tempfile::TempDir;

    fn write_tagged_wav(path: &Path, title: &str, artist: &str, album: &str, track: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        write_minimal_wav(path);
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title(title.to_string());
        tag.set_artist(artist.to_string());
        tag.set_album(album.to_string());
        tag.set_track(track);
        tag.insert_text(ItemKey::AlbumArtist, artist.to_string());
        tag.insert_text(ItemKey::RecordingDate, "2016".to_string());
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn scan_indexes_skips_unchanged_tracks_moves_and_marks_missing() {
        let dir = TempDir::new().unwrap();
        let track1 = dir
            .path()
            .join("Soundtracks/Games/T/Tyranny/01 Terratus.wav");
        let cover = dir.path().join("Soundtracks/Games/T/Tyranny/cover.jpg");
        write_tagged_wav(&track1, "Terratus", "Justin E. Bell", "Tyranny", 1);
        fs::write(&cover, b"fakejpeg").unwrap();

        let mut store = Store::open_in_memory().unwrap();

        // First scan adds track and detects cover + soundtrack=game.
        let r1 = scan_library(&mut store, dir.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r1.added, 1);
        assert_eq!(r1.errors.len(), 0);

        let details = store
            .show_releases(
                &Query::parse("soundtrack:game").unwrap(),
                &ListOptions::default(),
            )
            .unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(
            details[0].art_path.as_deref(),
            Some("Soundtracks/Games/T/Tyranny/cover.jpg")
        );
        let track_id = details[0].tracks[0].id;
        store.set_track_attr(track_id, "mood", "epic").unwrap();

        // Second scan skips unchanged file.
        let r2 = scan_library(&mut store, dir.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r2.unchanged, 1);
        assert_eq!(r2.added, 0);

        // Move file and rescan: move is detected in place, preserving track_id and mood attr.
        let moved_path = dir
            .path()
            .join("Soundtracks/Games/T/Tyranny (Deluxe)/01 Terratus.wav");
        fs::create_dir_all(moved_path.parent().unwrap()).unwrap();
        fs::rename(&track1, &moved_path).unwrap();

        let r3 = scan_library(&mut store, dir.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r3.moved, 1);
        assert_eq!(r3.marked_missing, 0);

        let hits = store
            .query_tracks(&Query::parse("mood:epic").unwrap(), &ListOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, track_id);
        assert_eq!(
            hits[0].rel_path,
            "Soundtracks/Games/T/Tyranny (Deluxe)/01 Terratus.wav"
        );

        // Delete file and rescan: marked missing, not deleted.
        fs::remove_file(&moved_path).unwrap();
        let r4 = scan_library(&mut store, dir.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r4.marked_missing, 1);
        assert!(
            store
                .query_tracks(&Query::parse("").unwrap(), &ListOptions::default())
                .unwrap()
                .is_empty()
        );
        let missing = store
            .query_tracks(
                &Query::parse("").unwrap(),
                &ListOptions {
                    only_missing: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(missing.len(), 1);
    }
}
