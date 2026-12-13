use crate::config::{Config, ImportMode};
use crate::matcher::{
    IncomingFileSummary, IncomingGroup, MatchCandidate, MatchDecision, decide_match,
    score_candidate,
};
use crate::model::{CreditRole, Idiom, Provenance, ProvenanceSource, ReleaseDetail, TrackDetail};
use crate::ops::{
    AttrEdit, HookEvent, HookPayload, HookWarning, OpsError, UndoOp, has_front_cover, run_hook,
};
use crate::paths::{PathError, PathOptions, compile_rules, parent_dir, plan_library_paths};
use crate::provider::acoustid::AcoustIdClient;
use crate::provider::coverart::CoverArtClient;
use crate::provider::fingerprint::fingerprint_file;
use crate::provider::musicbrainz::MusicBrainzClient;
use crate::provider::{
    CatalogRelease, CatalogTrack, CoverArt, HttpTransport, MetadataProvider, ProviderError,
};
use crate::store::{ReviewRow, Store, StoreError, unix_now_secs};
use crate::tags::{
    TagError, TagFieldDiff, TagSnapshot, catalog_composers, compute_head_hash, cover_priority,
    into_scanned_track, is_audio_path, read_tags, write_catalog_tags,
};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("path error: {0}")]
    Path(#[from] PathError),
    #[error("tag error: {0}")]
    Tag(#[from] TagError),
    #[error("operation error: {0}")]
    Ops(#[from] OpsError),
    #[error("filesystem error: {0}")]
    Io(#[from] io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("import source not found: {0}")]
    InvalidSource(PathBuf),
    #[error("review item #{0} not found")]
    ReviewNotFound(i64),
    #[error("review item #{0} is not pending (status: {1})")]
    ReviewNotPending(i64, String),
    #[error("review item #{0} is not skipped (status: {1})")]
    ReviewNotSkipped(i64, String),
    #[error("candidate #{0} out of range (only {1} available)")]
    CandidateOutOfRange(usize, usize),
    #[error("musicbrainz release `{0}` not found")]
    ReleaseNotFound(String),
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub mode: ImportMode,
    pub auto_apply_threshold: f64,
    pub fingerprint: bool,
    pub fetch_art: bool,
    pub embed_art: bool,
    pub no_autotag: bool,
    pub force_review: bool,
    pub offline: bool,
    pub dry_run: bool,
    pub acoustid_api_key: Option<String>,
    pub extra_attrs: Vec<AttrEdit>,
}

impl ImportOptions {
    pub fn from_config(config: &Config) -> Self {
        Self {
            mode: config.import.mode,
            auto_apply_threshold: config.import.auto_apply_threshold,
            fingerprint: config.import.fingerprint,
            fetch_art: config.import.fetch_art,
            embed_art: config.library.embed_art,
            no_autotag: false,
            force_review: false,
            offline: false,
            dry_run: false,
            acoustid_api_key: config.import.resolved_acoustid_key(),
            extra_attrs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewItemPayload {
    pub group: IncomingGroup,
    pub candidates: Vec<MatchCandidate>,
    pub mode: ImportMode,
    pub extra_attrs: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportedReleaseSummary {
    pub source_dir: PathBuf,
    pub release_title: String,
    pub album_artist: String,
    pub provenance: ProvenanceSource,
    pub score: Option<f64>,
    pub track_count: usize,
    pub dest_dir: String,
    pub batch_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_warnings: Vec<HookWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueuedReviewSummary {
    pub review_id: Option<i64>,
    pub source_dir: PathBuf,
    pub reason: String,
    pub best_score: Option<f64>,
    pub track_count: usize,
    pub top_candidate: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub imported: Vec<ImportedReleaseSummary>,
    pub queued: Vec<QueuedReviewSummary>,
    pub errors: Vec<String>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_warnings: Vec<HookWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewSummary {
    pub id: i64,
    pub source_dir: String,
    pub status: String,
    pub reason: String,
    pub best_score: Option<f64>,
    pub track_count: usize,
    pub candidates: usize,
    pub top_candidate: Option<String>,
}

/// Discovers incoming releases, fingerprints and identifies them in parallel, auto-applies
/// high-confidence matches, and parks uncertain/unmatched groups in `review_queue`.
pub fn import_paths(
    store: &mut Store,
    config: &Config,
    root: &Path,
    sources: &[PathBuf],
    opts: &ImportOptions,
    http: Option<&dyn HttpTransport>,
) -> Result<ImportReport, ImportError> {
    let started = Instant::now();
    let raw_groups = discover_incoming_groups(sources, &config.library.clutter)?;
    let mut errors = Vec::new();

    // Parse incoming tags and compute in-process Chromaprint fingerprints in parallel.
    let do_fp = opts.fingerprint && !opts.no_autotag && !opts.offline;
    let prepared: Vec<Result<IncomingGroup, String>> = raw_groups
        .into_par_iter()
        .map(|raw_group| {
            let DiscoveredGroup {
                source_dir,
                files,
                local_cover,
            } = raw_group;
            let mut summaries = Vec::with_capacity(files.len());
            for abs_path in files {
                let raw = read_tags(&abs_path)
                    .map_err(|e| format!("{}: {}", abs_path.display(), e.message))?;
                let fingerprint = if do_fp {
                    fingerprint_file(&abs_path).ok()
                } else {
                    None
                };
                let file_name = abs_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                summaries.push(IncomingFileSummary {
                    abs_path,
                    file_name,
                    title: raw.title,
                    artist: raw.artist,
                    album: raw.album,
                    album_artist: raw.album_artist,
                    disc_number: raw.disc_number,
                    track_number: raw.track_number,
                    year: raw.year,
                    length_ms: raw.length_ms,
                    mb_release_id: raw.mb_release_id,
                    mb_recording_id: raw.mb_recording_id,
                    acoustid_id: raw.acoustid_id,
                    fingerprint,
                });
            }
            summaries.sort_by(|a, b| {
                (
                    a.disc_number.unwrap_or(1),
                    a.track_number.unwrap_or(0),
                    &a.file_name,
                )
                    .cmp(&(
                        b.disc_number.unwrap_or(1),
                        b.track_number.unwrap_or(0),
                        &b.file_name,
                    ))
            });
            Ok(IncomingGroup {
                source_dir,
                files: summaries,
                local_cover,
            })
        })
        .collect();

    let mut imported = Vec::new();
    let mut queued = Vec::new();
    let extra_attr_pairs: Vec<(String, String)> = opts
        .extra_attrs
        .iter()
        .filter_map(|e| e.value.as_ref().map(|v| (e.key.clone(), v.clone())))
        .collect();

    for res in prepared {
        let mut group = match res {
            Ok(g) => g,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };

        if opts.no_autotag {
            if opts.dry_run {
                imported.push(ImportedReleaseSummary {
                    source_dir: group.source_dir.clone(),
                    release_title: group
                        .majority_album()
                        .unwrap_or_else(|| "Unknown Album".into()),
                    album_artist: group
                        .majority_album_artist()
                        .unwrap_or_else(|| "Unknown Artist".into()),
                    provenance: ProvenanceSource::Local,
                    score: None,
                    track_count: group.files.len(),
                    dest_dir: "(dry-run)".to_string(),
                    batch_id: None,
                    hook_warnings: Vec::new(),
                });
            } else {
                match commit_as_is(
                    store,
                    config,
                    root,
                    &group,
                    opts.mode,
                    &extra_attr_pairs,
                    None,
                ) {
                    Ok(summary) => imported.push(summary),
                    Err(e) => errors.push(format!("{}: {e}", group.source_dir.display())),
                }
            }
            continue;
        }

        let candidates = match (opts.offline, http) {
            (false, Some(transport)) => match fetch_candidates(&mut group, opts, transport) {
                Ok(c) => c,
                Err(e) => {
                    errors.push(format!("{}: {e}", group.source_dir.display()));
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };

        let decision = if opts.force_review {
            MatchDecision::NeedsReview {
                reason: "forced_review".to_string(),
                best_score: candidates.first().map(|c| c.score),
            }
        } else {
            decide_match(&candidates, opts.auto_apply_threshold)
        };

        match decision {
            MatchDecision::AutoApply { candidate_index } => {
                let candidate = &candidates[candidate_index];
                if opts.dry_run {
                    imported.push(ImportedReleaseSummary {
                        source_dir: group.source_dir.clone(),
                        release_title: candidate.release.title.clone(),
                        album_artist: candidate.release.album_artist.clone(),
                        provenance: candidate.release.source,
                        score: Some(candidate.score),
                        track_count: group.files.len(),
                        dest_dir: "(dry-run)".to_string(),
                        batch_id: None,
                        hook_warnings: Vec::new(),
                    });
                } else {
                    match commit_matched(
                        store,
                        config,
                        root,
                        &group,
                        candidate,
                        opts.mode,
                        opts.fetch_art,
                        opts.embed_art,
                        &extra_attr_pairs,
                        http,
                        None,
                    ) {
                        Ok(summary) => imported.push(summary),
                        Err(e) => errors.push(format!("{}: {e}", group.source_dir.display())),
                    }
                }
            }
            MatchDecision::NeedsReview { reason, best_score } => {
                let top_candidate = candidates.first().map(|c| {
                    format!(
                        "{} — {} ({:.0}%)",
                        c.release.album_artist,
                        c.release.title,
                        c.score * 100.0
                    )
                });
                let track_count = group.files.len();
                let source_dir = group.source_dir.clone();
                let review_id = if opts.dry_run {
                    None
                } else {
                    let payload = ReviewItemPayload {
                        group,
                        candidates,
                        mode: opts.mode,
                        extra_attrs: extra_attr_pairs.clone(),
                    };
                    let json = serde_json::to_string(&payload)?;
                    let id = store.enqueue_review(
                        &source_dir.display().to_string(),
                        &reason,
                        best_score,
                        &json,
                        unix_now_secs(),
                    )?;
                    Some(id)
                };
                queued.push(QueuedReviewSummary {
                    review_id,
                    source_dir,
                    reason,
                    best_score,
                    track_count,
                    top_candidate,
                });
            }
        }
    }

    let mut hook_warnings = Vec::new();
    let imported_tracks: usize = imported.iter().map(|r| r.track_count).sum();
    if !opts.dry_run && imported_tracks > 0 {
        let batch_ids: Vec<i64> = imported.iter().filter_map(|r| r.batch_id).collect();
        let dest_dirs: Vec<String> = imported
            .iter()
            .filter(|r| !r.dest_dir.is_empty())
            .map(|r| r.dest_dir.clone())
            .collect();
        let payload = HookPayload::new(
            HookEvent::PostImport,
            root,
            imported_tracks,
            batch_ids,
            dest_dirs,
        );
        if let Some(warning) = run_hook(config, HookEvent::PostImport, &payload) {
            hook_warnings.push(warning);
        }
    }

    Ok(ImportReport {
        imported,
        queued,
        errors,
        elapsed_ms: started.elapsed().as_millis() as u64,
        hook_warnings,
    })
}

pub fn list_reviews(
    store: &Store,
    include_resolved: bool,
) -> Result<Vec<ReviewSummary>, ImportError> {
    let status_filter = (!include_resolved).then_some("pending");
    let rows = store.list_review_items(status_filter)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let payload: ReviewItemPayload = serde_json::from_str(&row.payload_json)?;
        let top_candidate = payload.candidates.first().map(|c| {
            format!(
                "{} — {} ({:.0}%)",
                c.release.album_artist,
                c.release.title,
                c.score * 100.0
            )
        });
        out.push(ReviewSummary {
            id: row.id,
            source_dir: row.source_dir,
            status: row.status,
            reason: row.reason,
            best_score: row.best_score,
            track_count: payload.group.files.len(),
            candidates: payload.candidates.len(),
            top_candidate,
        });
    }
    Ok(out)
}

pub fn load_review_payload(
    store: &Store,
    review_id: i64,
) -> Result<(ReviewRow, ReviewItemPayload), ImportError> {
    let row = store
        .load_review_item(review_id)?
        .ok_or(ImportError::ReviewNotFound(review_id))?;
    let payload: ReviewItemPayload = serde_json::from_str(&row.payload_json)?;
    Ok((row, payload))
}

pub fn apply_review_candidate(
    store: &mut Store,
    config: &Config,
    root: &Path,
    review_id: i64,
    candidate_index: usize,
    extra_attrs: &[(String, String)],
    http: Option<&dyn HttpTransport>,
) -> Result<ImportedReleaseSummary, ImportError> {
    let (row, payload) = load_review_payload(store, review_id)?;
    if row.status != "pending" {
        return Err(ImportError::ReviewNotPending(review_id, row.status));
    }
    let Some(candidate) = payload.candidates.get(candidate_index) else {
        return Err(ImportError::CandidateOutOfRange(
            candidate_index + 1,
            payload.candidates.len(),
        ));
    };

    let attrs = merge_attrs(&payload.extra_attrs, extra_attrs);

    let mut summary = commit_matched(
        store,
        config,
        root,
        &payload.group,
        candidate,
        payload.mode,
        config.import.fetch_art,
        config.library.embed_art,
        &attrs,
        http,
        Some(review_id),
    )?;
    store.update_review_status(review_id, "applied", unix_now_secs())?;
    if summary.track_count > 0 {
        let batch_ids = summary.batch_id.into_iter().collect();
        let paths = (!summary.dest_dir.is_empty())
            .then(|| summary.dest_dir.clone())
            .into_iter()
            .collect();
        let hook_payload = HookPayload::new(
            HookEvent::PostImport,
            root,
            summary.track_count,
            batch_ids,
            paths,
        );
        if let Some(warning) = run_hook(config, HookEvent::PostImport, &hook_payload) {
            summary.hook_warnings.push(warning);
        }
    }
    Ok(summary)
}

pub fn apply_review_as_is(
    store: &mut Store,
    config: &Config,
    root: &Path,
    review_id: i64,
    extra_attrs: &[(String, String)],
) -> Result<ImportedReleaseSummary, ImportError> {
    let (row, payload) = load_review_payload(store, review_id)?;
    if row.status != "pending" {
        return Err(ImportError::ReviewNotPending(review_id, row.status));
    }
    let attrs = merge_attrs(&payload.extra_attrs, extra_attrs);

    let mut summary = commit_as_is(
        store,
        config,
        root,
        &payload.group,
        payload.mode,
        &attrs,
        Some(review_id),
    )?;
    store.update_review_status(review_id, "applied", unix_now_secs())?;
    if summary.track_count > 0 {
        let batch_ids = summary.batch_id.into_iter().collect();
        let paths = (!summary.dest_dir.is_empty())
            .then(|| summary.dest_dir.clone())
            .into_iter()
            .collect();
        let hook_payload = HookPayload::new(
            HookEvent::PostImport,
            root,
            summary.track_count,
            batch_ids,
            paths,
        );
        if let Some(warning) = run_hook(config, HookEvent::PostImport, &hook_payload) {
            summary.hook_warnings.push(warning);
        }
    }
    Ok(summary)
}

pub fn add_review_mbid_candidate(
    store: &mut Store,
    review_id: i64,
    mbid: &str,
    http: &dyn HttpTransport,
) -> Result<ReviewItemPayload, ImportError> {
    let (row, mut payload) = load_review_payload(store, review_id)?;
    if row.status != "pending" {
        return Err(ImportError::ReviewNotPending(review_id, row.status));
    }
    let mb = MusicBrainzClient::new(http);
    let release = mb
        .lookup_release(mbid.trim())?
        .ok_or_else(|| ImportError::ReleaseNotFound(mbid.to_string()))?;
    let scored = score_candidate(&payload.group, release);
    payload
        .candidates
        .retain(|c| c.release.mb_release_id != scored.release.mb_release_id);
    payload.candidates.insert(0, scored);
    let best_score = payload.candidates.first().map(|c| c.score);
    let json = serde_json::to_string(&payload)?;
    store.update_review_payload(review_id, &row.reason, best_score, &json, unix_now_secs())?;
    Ok(payload)
}

pub fn skip_review_item(store: &mut Store, review_id: i64) -> Result<(), ImportError> {
    let row = store
        .load_review_item(review_id)?
        .ok_or(ImportError::ReviewNotFound(review_id))?;
    if row.status != "pending" {
        return Err(ImportError::ReviewNotPending(review_id, row.status));
    }
    store.update_review_status(review_id, "skipped", unix_now_secs())?;
    Ok(())
}

/// Puts a skipped review item back in the queue.
pub fn reopen_review_item(store: &mut Store, review_id: i64) -> Result<(), ImportError> {
    let row = store
        .load_review_item(review_id)?
        .ok_or(ImportError::ReviewNotFound(review_id))?;
    if row.status != "skipped" {
        return Err(ImportError::ReviewNotSkipped(review_id, row.status));
    }
    store.update_review_status(review_id, "pending", unix_now_secs())?;
    Ok(())
}

/// Release attributes for an import: the review item's own, then the session's. One value per
/// key (case-insensitive); the later one wins and the earlier spelling and position stay.
pub fn merge_attrs(base: &[(String, String)], extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::with_capacity(base.len() + extra.len());
    for (key, value) in base.iter().chain(extra) {
        match merged.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            Some(slot) => slot.1.clone_from(value),
            None => merged.push((key.clone(), value.clone())),
        }
    }
    merged
}

fn fetch_candidates(
    group: &mut IncomingGroup,
    opts: &ImportOptions,
    http: &dyn HttpTransport,
) -> Result<Vec<MatchCandidate>, ProviderError> {
    let mb = MusicBrainzClient::new(http);
    let mut candidate_ids: Vec<String> = Vec::new();
    let mut push_unique = |id: String| {
        if !id.is_empty() && !candidate_ids.contains(&id) {
            candidate_ids.push(id);
        }
    };

    // 1. Direct MusicBrainz release ID already embedded in tags.
    if let Some(mbid) = group.majority_mb_release_id() {
        push_unique(mbid);
    }

    // 2. AcoustID fingerprint lookup on up to 3 representative tracks when an API key is configured.
    if let Some(api_key) = opts.acoustid_api_key.as_deref() {
        let acoustid = AcoustIdClient::new(http);
        let mut release_votes: HashMap<String, usize> = HashMap::new();
        for file in group.files.iter_mut().take(3) {
            let Some(fp) = &file.fingerprint else {
                continue;
            };
            if let Ok(hits) = acoustid.lookup(api_key, fp.duration_secs, &fp.compressed_b64)
                && let Some(top) = hits.first()
            {
                if file.acoustid_id.is_none() {
                    file.acoustid_id = Some(top.acoustid_id.clone());
                }
                for rel_id in &top.release_ids {
                    *release_votes.entry(rel_id.clone()).or_insert(0) += 1;
                }
                if top.release_ids.is_empty()
                    && let Some(rec_id) = top.recording_ids.first()
                    && let Ok(rels) = mb.lookup_recording_releases(rec_id)
                {
                    for rel_id in rels.into_iter().take(3) {
                        *release_votes.entry(rel_id).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut ranked_rels: Vec<(String, usize)> = release_votes.into_iter().collect();
        ranked_rels.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (rel_id, _) in ranked_rels.into_iter().take(4) {
            push_unique(rel_id);
        }
    }

    // 3. MusicBrainz release search by album + artist (+ track count).
    let album = group.majority_album();
    let artist = group.majority_album_artist();
    if album.is_some() || artist.is_some() {
        let mut ids =
            mb.search_releases(album.as_deref(), artist.as_deref(), Some(group.files.len()))?;
        if ids.is_empty() {
            ids = mb.search_releases(album.as_deref(), artist.as_deref(), None)?;
        }
        for id in ids {
            push_unique(id);
        }
    }

    let mut scored = Vec::new();
    for mbid in candidate_ids.into_iter().take(5) {
        if let Some(release) = mb.lookup_release(&mbid)? {
            scored.push(score_candidate(group, release));
        }
    }
    scored.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(scored)
}

/// Release-level attributes as stored: lowercase keys, the later value of a key wins.
fn release_attrs(extra_attrs: &[(String, String)]) -> BTreeMap<String, String> {
    extra_attrs
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect()
}

/// The release `candidate` would become: its mapped tracks, numbered -1, -2, … in mapping order.
fn synth_matched_release(
    group: &IncomingGroup,
    candidate: &MatchCandidate,
    r_attrs: &BTreeMap<String, String>,
) -> ReleaseDetail {
    let idiom = infer_release_idiom(&candidate.release, r_attrs);
    let synth_tracks: Vec<TrackDetail> = candidate
        .mappings
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let inc = &group.files[m.incoming_index];
            let cat = &candidate.release.tracks[m.catalog_index];
            let ext = inc
                .abs_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("flac")
                .to_ascii_lowercase();
            TrackDetail {
                id: -((i as i64) + 1),
                release_id: -1,
                rel_path: format!("incoming/{i}.{ext}"),
                size_bytes: 0,
                head_hash: String::new(),
                title: cat.title.clone(),
                artist: cat.artist.clone(),
                album_artist: candidate.release.album_artist.clone(),
                album: candidate.release.title.clone(),
                genre: None,
                disc_number: Some(cat.disc_number),
                disc_total: Some(cat.disc_total),
                track_number: Some(cat.track_number),
                track_total: Some(cat.track_total),
                work: cat.work.clone(),
                movement: None,
                movement_number: None,
                year: candidate.release.year,
                length_ms: inc.length_ms,
                format: ext,
                lossless: true,
                sample_rate: None,
                bit_depth: None,
                channels: None,
                bitrate_kbps: None,
                isrc: cat.isrc.clone(),
                mb_recording_id: cat.mb_recording_id.clone(),
                mb_track_id: cat.mb_track_id.clone(),
                acoustid_id: inc.acoustid_id.clone(),
                provenance: Provenance {
                    source: candidate.release.source,
                    confidence: Some(candidate.score),
                },
                missing: false,
                credits: cat.credits.clone(),
                attrs: BTreeMap::new(),
            }
        })
        .collect();

    ReleaseDetail {
        id: -1,
        title: candidate.release.title.clone(),
        album_artist: candidate.release.album_artist.clone(),
        year: candidate.release.year,
        original_year: candidate.release.original_year,
        idiom,
        label: candidate.release.label.clone(),
        catalog_number: candidate.release.catalog_number.clone(),
        mb_release_id: Some(candidate.release.mb_release_id.clone()),
        mb_release_group_id: candidate.release.mb_release_group_id.clone(),
        art_path: None,
        provenance: Provenance {
            source: candidate.release.source,
            confidence: Some(candidate.score),
        },
        attrs: r_attrs.clone(),
        tracks: synth_tracks,
    }
}

/// The release an as-is import would create from the group's own tags: one track per incoming
/// file, numbered -1, -2, … in file order.
fn synth_as_is_release(group: &IncomingGroup, r_attrs: &BTreeMap<String, String>) -> ReleaseDetail {
    let album_title = group
        .majority_album()
        .unwrap_or_else(|| "Unknown Album".to_string());
    let album_artist = group
        .majority_album_artist()
        .unwrap_or_else(|| "Unknown Artist".to_string());

    let synth_tracks: Vec<TrackDetail> = group
        .files
        .iter()
        .enumerate()
        .map(|(i, inc)| {
            let ext = inc
                .abs_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("flac")
                .to_ascii_lowercase();
            TrackDetail {
                id: -((i as i64) + 1),
                release_id: -1,
                rel_path: format!("incoming/{i}.{ext}"),
                size_bytes: 0,
                head_hash: String::new(),
                title: inc.title.clone().unwrap_or_else(|| inc.file_name.clone()),
                artist: inc.artist.clone().unwrap_or_else(|| album_artist.clone()),
                album_artist: album_artist.clone(),
                album: album_title.clone(),
                genre: None,
                disc_number: inc.disc_number,
                disc_total: None,
                track_number: inc.track_number,
                track_total: Some(group.files.len() as u32),
                work: None,
                movement: None,
                movement_number: None,
                year: inc.year,
                length_ms: inc.length_ms,
                format: ext,
                lossless: true,
                sample_rate: None,
                bit_depth: None,
                channels: None,
                bitrate_kbps: None,
                isrc: None,
                mb_recording_id: inc.mb_recording_id.clone(),
                mb_track_id: None,
                acoustid_id: inc.acoustid_id.clone(),
                provenance: Provenance {
                    source: ProvenanceSource::Local,
                    confidence: None,
                },
                missing: false,
                credits: Vec::new(),
                attrs: BTreeMap::new(),
            }
        })
        .collect();

    let idiom = if r_attrs.contains_key("soundtrack") {
        Idiom::Score
    } else {
        Idiom::Album
    };

    ReleaseDetail {
        id: -1,
        title: album_title,
        album_artist,
        year: group.files.iter().find_map(|f| f.year),
        original_year: None,
        idiom,
        label: None,
        catalog_number: None,
        mb_release_id: None,
        mb_release_group_id: None,
        art_path: None,
        provenance: Provenance {
            source: ProvenanceSource::Local,
            confidence: None,
        },
        attrs: r_attrs.clone(),
        tracks: synth_tracks,
    }
}

/// Runs the shared path engine over `library` plus `synth` and returns the relative destination
/// of each synthetic track by id. `library` is left as it was.
fn plan_synthetic_paths(
    library: &mut Vec<ReleaseDetail>,
    synth: ReleaseDetail,
    config: &Config,
) -> Result<HashMap<i64, String>, ImportError> {
    let rules = compile_rules(&config.effective_path_rules())?;
    let path_opts = PathOptions {
        asciify: config.library.asciify_paths,
        per_disc_numbering: config.library.per_disc_numbering,
    };
    library.push(synth);
    let planned = plan_library_paths(library, &rules, path_opts);
    library.pop();
    Ok(planned?)
}

/// Where each of `candidate`'s mappings lands under `root`, in mapping order.
fn matched_destinations(
    library: &mut Vec<ReleaseDetail>,
    config: &Config,
    root: &Path,
    group: &IncomingGroup,
    candidate: &MatchCandidate,
    mode: ImportMode,
    r_attrs: &BTreeMap<String, String>,
) -> Result<Vec<String>, ImportError> {
    let synth = synth_matched_release(group, candidate, r_attrs);
    let planned = plan_synthetic_paths(library, synth, config)?;
    candidate
        .mappings
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let inc = &group.files[m.incoming_index];
            compute_dest_rel_path(mode, root, &inc.abs_path, &planned[&-((i as i64) + 1)])
        })
        .collect()
}

/// Where each incoming file lands under `root` when imported with its own tags, in file order.
fn as_is_destinations(
    library: &mut Vec<ReleaseDetail>,
    config: &Config,
    root: &Path,
    group: &IncomingGroup,
    mode: ImportMode,
    r_attrs: &BTreeMap<String, String>,
) -> Result<Vec<String>, ImportError> {
    let synth = synth_as_is_release(group, r_attrs);
    let planned = plan_synthetic_paths(library, synth, config)?;
    group
        .files
        .iter()
        .enumerate()
        .map(|(i, inc)| {
            compute_dest_rel_path(mode, root, &inc.abs_path, &planned[&-((i as i64) + 1)])
        })
        .collect()
}

/// Whether the import writes tags into the user's only copy of the file, so undo must put the
/// old tags back (a reflink or copy leaves the original untouched and undo deletes the copy).
const fn retags_original(mode: ImportMode) -> bool {
    matches!(mode, ImportMode::Move | ImportMode::InPlace)
}

fn snapshot_tags(path: &Path) -> Result<TagSnapshot, ImportError> {
    Ok(TagSnapshot::from_raw(&read_tags(path)?))
}

/// Sets `attrs` on a release, journaling each change so undo restores what was there before.
fn set_release_attrs(
    store: &Store,
    release_id: i64,
    attrs: &BTreeMap<String, String>,
    undo_ops: &mut Vec<UndoOp>,
) -> Result<(), ImportError> {
    for (key, value) in attrs {
        let before = store.get_release_attr(release_id, key)?;
        if before.as_deref() == Some(value.as_str()) {
            continue;
        }
        store.set_release_attr(release_id, key, value)?;
        undo_ops.push(UndoOp::SetReleaseAttr {
            release_id,
            key: key.clone(),
            before,
            after: Some(value.clone()),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn commit_matched(
    store: &mut Store,
    config: &Config,
    root: &Path,
    group: &IncomingGroup,
    candidate: &MatchCandidate,
    mode: ImportMode,
    fetch_art: bool,
    embed_art: bool,
    extra_attrs: &[(String, String)],
    http: Option<&dyn HttpTransport>,
    resolves_review: Option<i64>,
) -> Result<ImportedReleaseSummary, ImportError> {
    let cover = resolve_cover_art(
        group,
        Some(&candidate.release.mb_release_id),
        fetch_art,
        http,
    );

    let r_attrs = release_attrs(extra_attrs);
    let mut library = store.load_all_present_releases()?;
    let rel_paths =
        matched_destinations(&mut library, config, root, group, candidate, mode, &r_attrs)?;

    let now = unix_now_secs();
    // Undo runs the journal backwards: recorded first, the review item reopens last, once the
    // files and rows of the import are back where they were.
    let mut undo_ops: Vec<UndoOp> = resolves_review
        .map(|review_id| UndoOp::ReopenReview { review_id })
        .into_iter()
        .collect();
    let mut release_ids = BTreeSet::new();
    let mut dest_dir_sample = String::new();
    let mut wrote_cover_dirs: HashSet<String> = HashSet::new();

    for (mapping, rel_path) in candidate.mappings.iter().zip(rel_paths) {
        let inc = &group.files[mapping.incoming_index];
        let cat = &candidate.release.tracks[mapping.catalog_index];
        let dest_abs = root.join(&rel_path);

        place_incoming_file(mode, &inc.abs_path, &dest_abs)?;
        let tags_before = retags_original(mode)
            .then(|| snapshot_tags(&dest_abs))
            .transpose()?;
        // An embedded cover can't be restored from the journal, but one that wasn't there
        // before can be taken out again.
        let embeds_new_cover =
            retags_original(mode) && embed_art && cover.is_some() && !has_front_cover(&dest_abs)?;
        write_catalog_tags(
            &dest_abs,
            &candidate.release,
            cat,
            inc.acoustid_id.as_deref(),
            cover.as_ref(),
            embed_art,
        )?;
        let tag_edit = match tags_before {
            Some(before) => Some((before, snapshot_tags(&dest_abs)?)),
            None => None,
        };

        let dest_dir = parent_dir(&rel_path).to_string();
        if dest_dir_sample.is_empty() {
            dest_dir_sample = dest_dir.clone();
        }
        let art_rel = write_folder_cover(
            root,
            &dest_dir,
            &config.library.art_filename,
            cover.as_ref(),
            &mut wrote_cover_dirs,
            &mut undo_ops,
        )?;

        let (track_id, release_id) = index_placed_file(
            store,
            &dest_abs,
            rel_path.clone(),
            art_rel,
            candidate.release.source,
            Some(candidate.score),
            now,
        )?;
        release_ids.insert(release_id);
        undo_ops.push(UndoOp::ImportTrack {
            track_id,
            rel_path: rel_path.clone(),
            source_path: Some(inc.abs_path.display().to_string()),
            was_moved: mode == ImportMode::Move,
            in_place: mode == ImportMode::InPlace,
        });
        // After the import op, so undo restores the tags while the file is still in the library.
        if let Some((before, after)) = tag_edit
            && before != after
        {
            undo_ops.push(UndoOp::WriteTags {
                track_id,
                rel_path: rel_path.clone(),
                before: Box::new(before),
                after: Box::new(after),
            });
        }
        if embeds_new_cover {
            undo_ops.push(UndoOp::RemoveEmbeddedCover { rel_path });
        }
    }

    for release_id in release_ids {
        set_release_attrs(store, release_id, &r_attrs, &mut undo_ops)?;
    }

    let serialized = serialize_ops(&undo_ops)?;
    let summary_text = format!(
        "import {} — {} ({} track(s))",
        candidate.release.album_artist,
        candidate.release.title,
        candidate.mappings.len()
    );
    let batch_id = store.record_undo_batch("import", &summary_text, &serialized, now)?;

    Ok(ImportedReleaseSummary {
        source_dir: group.source_dir.clone(),
        release_title: candidate.release.title.clone(),
        album_artist: candidate.release.album_artist.clone(),
        provenance: candidate.release.source,
        score: Some(candidate.score),
        track_count: candidate.mappings.len(),
        dest_dir: dest_dir_sample,
        batch_id: Some(batch_id),
        hook_warnings: Vec::new(),
    })
}

fn commit_as_is(
    store: &mut Store,
    config: &Config,
    root: &Path,
    group: &IncomingGroup,
    mode: ImportMode,
    extra_attrs: &[(String, String)],
    resolves_review: Option<i64>,
) -> Result<ImportedReleaseSummary, ImportError> {
    let cover = resolve_cover_art(group, None, false, None);
    let r_attrs = release_attrs(extra_attrs);
    let album_title = group
        .majority_album()
        .unwrap_or_else(|| "Unknown Album".to_string());
    let album_artist = group
        .majority_album_artist()
        .unwrap_or_else(|| "Unknown Artist".to_string());

    let mut library = store.load_all_present_releases()?;
    let rel_paths = as_is_destinations(&mut library, config, root, group, mode, &r_attrs)?;

    let now = unix_now_secs();
    // Recorded first so undo, which runs backwards, reopens the review item last.
    let mut undo_ops: Vec<UndoOp> = resolves_review
        .map(|review_id| UndoOp::ReopenReview { review_id })
        .into_iter()
        .collect();
    let mut release_ids = BTreeSet::new();
    let mut dest_dir_sample = String::new();
    let mut wrote_cover_dirs = HashSet::new();

    for (inc, rel_path) in group.files.iter().zip(rel_paths) {
        let dest_abs = root.join(&rel_path);
        place_incoming_file(mode, &inc.abs_path, &dest_abs)?;

        let dest_dir = parent_dir(&rel_path).to_string();
        if dest_dir_sample.is_empty() {
            dest_dir_sample = dest_dir.clone();
        }
        let art_rel = write_folder_cover(
            root,
            &dest_dir,
            &config.library.art_filename,
            cover.as_ref(),
            &mut wrote_cover_dirs,
            &mut undo_ops,
        )?;

        let (track_id, release_id) = index_placed_file(
            store,
            &dest_abs,
            rel_path.clone(),
            art_rel,
            ProvenanceSource::Local,
            None,
            now,
        )?;
        release_ids.insert(release_id);
        undo_ops.push(UndoOp::ImportTrack {
            track_id,
            rel_path,
            source_path: Some(inc.abs_path.display().to_string()),
            was_moved: mode == ImportMode::Move,
            in_place: mode == ImportMode::InPlace,
        });
    }

    for release_id in release_ids {
        set_release_attrs(store, release_id, &r_attrs, &mut undo_ops)?;
    }

    let serialized = serialize_ops(&undo_ops)?;
    let summary_text = format!(
        "import as-is {album_artist} — {album_title} ({} track(s))",
        group.files.len()
    );
    let batch_id = store.record_undo_batch("import", &summary_text, &serialized, now)?;

    Ok(ImportedReleaseSummary {
        source_dir: group.source_dir.clone(),
        release_title: album_title,
        album_artist,
        provenance: ProvenanceSource::Local,
        score: None,
        track_count: group.files.len(),
        dest_dir: dest_dir_sample,
        batch_id: Some(batch_id),
        hook_warnings: Vec::new(),
    })
}

/// How applying a review choice treats one incoming file.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedFile {
    /// Where the file lands; `None` when the choice leaves it behind (no track of the release
    /// pairs with it).
    pub dest: Option<PlannedDest>,
    /// The tag fields the import rewrites, changed ones only. Empty for as-is imports, which
    /// keep every tag.
    pub tag_changes: Vec<TagFieldDiff>,
    /// Why the file's current tags could not be read, so `tag_changes` is unknown.
    pub unreadable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDest {
    /// Path under the library root.
    pub rel_path: String,
    /// A file already sits there and the import replaces it.
    pub replaces: bool,
}

/// What applying a review choice would do, worked out without touching disk or database. The
/// destinations come from the planner `commit_matched` and `commit_as_is` run, so a preview
/// cannot drift from the import.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportPlan {
    pub mode: ImportMode,
    /// One entry per incoming file, in the group's order.
    pub files: Vec<PlannedFile>,
}

/// Tag changes grouped for reading: what every written file gets alike, then what is left per
/// file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TagChangeSummary {
    /// Changes identical on every written file (empty unless two or more files are written).
    pub shared: Vec<TagFieldDiff>,
    /// How many files `shared` covers.
    pub shared_files: usize,
    /// Each file's remaining changes as (index into the group's files, changes).
    pub per_file: Vec<(usize, Vec<TagFieldDiff>)>,
}

impl ImportPlan {
    /// The folder the first written file lands in, as the import summary reports it.
    pub fn dest_dir(&self) -> Option<&str> {
        self.files
            .iter()
            .find_map(|f| f.dest.as_ref())
            .map(|d| parent_dir(&d.rel_path))
    }

    pub fn tag_change_summary(&self) -> TagChangeSummary {
        let written: Vec<(usize, &PlannedFile)> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.dest.is_some() && f.unreadable.is_none())
            .collect();
        let shared: Vec<TagFieldDiff> = match written.split_first() {
            Some(((_, first), rest)) if !rest.is_empty() => first
                .tag_changes
                .iter()
                .filter(|change| rest.iter().all(|(_, f)| f.tag_changes.contains(change)))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        let shared_files = if shared.is_empty() { 0 } else { written.len() };
        let per_file = written
            .iter()
            .filter_map(|(i, f)| {
                let own: Vec<TagFieldDiff> = f
                    .tag_changes
                    .iter()
                    .filter(|c| !shared.contains(c))
                    .cloned()
                    .collect();
                (!own.is_empty()).then_some((*i, own))
            })
            .collect();
        TagChangeSummary {
            shared,
            shared_files,
            per_file,
        }
    }
}

/// The tags currently on disk for an incoming group's files, in the group's order; a file that
/// cannot be read carries why instead.
pub struct IncomingTags(Vec<Result<TagSnapshot, String>>);

impl IncomingTags {
    pub fn read(group: &IncomingGroup) -> Self {
        Self(
            group
                .files
                .iter()
                .map(|f| {
                    snapshot_tags(&f.abs_path).map_err(|e| match e {
                        ImportError::Tag(t) => t.message,
                        other => other.to_string(),
                    })
                })
                .collect(),
        )
    }
}

fn planned_dest(root: &Path, mode: ImportMode, rel_path: String) -> PlannedDest {
    let replaces = mode != ImportMode::InPlace && root.join(&rel_path).exists();
    PlannedDest { rel_path, replaces }
}

/// Plans applying `payload.candidates[candidate_index]`. `library` is the present releases
/// (`Store::load_all_present_releases`); it is borrowed mutably to avoid copying it and comes
/// back unchanged.
pub fn plan_candidate_import(
    library: &mut Vec<ReleaseDetail>,
    config: &Config,
    root: &Path,
    payload: &ReviewItemPayload,
    candidate_index: usize,
    extra_attrs: &[(String, String)],
    current_tags: &IncomingTags,
) -> Result<ImportPlan, ImportError> {
    let Some(candidate) = payload.candidates.get(candidate_index) else {
        return Err(ImportError::CandidateOutOfRange(
            candidate_index + 1,
            payload.candidates.len(),
        ));
    };
    let r_attrs = release_attrs(&merge_attrs(&payload.extra_attrs, extra_attrs));
    let rel_paths = matched_destinations(
        library,
        config,
        root,
        &payload.group,
        candidate,
        payload.mode,
        &r_attrs,
    )?;

    let mut files: Vec<PlannedFile> = payload
        .group
        .files
        .iter()
        .map(|_| PlannedFile {
            dest: None,
            tag_changes: Vec::new(),
            unreadable: None,
        })
        .collect();
    for (mapping, rel_path) in candidate.mappings.iter().zip(rel_paths) {
        let planned = &mut files[mapping.incoming_index];
        planned.dest = Some(planned_dest(root, payload.mode, rel_path));
        let track = &candidate.release.tracks[mapping.catalog_index];
        let ext = payload.group.files[mapping.incoming_index]
            .abs_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        match &current_tags.0[mapping.incoming_index] {
            Ok(before) => {
                planned.tag_changes = catalog_tag_changes(before, &candidate.release, track, ext);
            }
            Err(why) => planned.unreadable = Some(why.clone()),
        }
    }
    Ok(ImportPlan {
        mode: payload.mode,
        files,
    })
}

/// Plans importing the group with its own tags.
pub fn plan_as_is_import(
    library: &mut Vec<ReleaseDetail>,
    config: &Config,
    root: &Path,
    payload: &ReviewItemPayload,
    extra_attrs: &[(String, String)],
) -> Result<ImportPlan, ImportError> {
    let r_attrs = release_attrs(&merge_attrs(&payload.extra_attrs, extra_attrs));
    let rel_paths = as_is_destinations(
        library,
        config,
        root,
        &payload.group,
        payload.mode,
        &r_attrs,
    )?;
    let files = rel_paths
        .into_iter()
        .map(|rel_path| PlannedFile {
            dest: Some(planned_dest(root, payload.mode, rel_path)),
            tag_changes: Vec::new(),
            unreadable: None,
        })
        .collect();
    Ok(ImportPlan {
        mode: payload.mode,
        files,
    })
}

/// The tag fields `write_catalog_tags` changes on a file now tagged `before`, as (before,
/// after) pairs of changed fields only. `file_ext` is the file's extension: only Vorbis-style
/// files take the work composer. A test writes a real file and compares, so the two stay in
/// step.
pub fn catalog_tag_changes(
    before: &TagSnapshot,
    release: &CatalogRelease,
    track: &CatalogTrack,
    file_ext: &str,
) -> Vec<TagFieldDiff> {
    TagSnapshot::diff(
        before,
        &catalog_tags_after(before, release, track, file_ext),
    )
}

fn catalog_tags_after(
    before: &TagSnapshot,
    release: &CatalogRelease,
    track: &CatalogTrack,
    file_ext: &str,
) -> TagSnapshot {
    // `set_or_remove_text` trims and drops empty values.
    let text = |s: &str| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    };
    let mut after = before.clone();
    after.title = Some(track.title.clone());
    after.artist = text(&track.artist);
    after.album_artist = text(&release.album_artist);
    after.album = Some(release.title.clone());
    after.track_number = Some(track.track_number);
    after.track_total = Some(track.track_total);
    after.disc_number = Some(track.disc_number);
    after.disc_total = Some(track.disc_total);
    if let Some(date) = release.effective_release_date() {
        after.year = crate::model::parse_year_prefix(&date).or(release.year);
        after.release_date = Some(date);
    }
    if let Some(orig_date) = release.effective_original_release_date() {
        after.original_year = crate::model::parse_year_prefix(&orig_date).or(release.original_year);
        after.original_release_date = Some(orig_date);
    }
    if let Some(label) = &release.label {
        after.label = text(label);
    }
    if let Some(number) = &release.catalog_number {
        after.catalog_number = text(number);
    }
    if let Some(isrc) = &track.isrc {
        after.isrc = text(isrc);
    }
    if let Some(work) = &track.work {
        after.work = text(work);
    }
    let (composers, distinct_original) = catalog_composers(track);
    if !composers.is_empty() {
        after.composer = Some(composers.join("; "));
    }
    let credited = |role: CreditRole| -> Option<String> {
        let names: Vec<String> = track
            .credits
            .iter()
            .filter(|c| c.role == role)
            .map(|c| match &c.instrument {
                Some(inst) => format!("{} ({inst})", c.name),
                None => c.name.clone(),
            })
            .collect();
        (!names.is_empty()).then(|| names.join("; "))
    };
    for (role, field) in [
        (CreditRole::Conductor, &mut after.conductor),
        (CreditRole::Arranger, &mut after.arranger),
        (CreditRole::Lyricist, &mut after.lyricist),
        (CreditRole::Producer, &mut after.producer),
        (CreditRole::Engineer, &mut after.engineer),
    ] {
        if let Some(names) = credited(role) {
            *field = Some(names);
        }
    }
    if (!composers.is_empty() || distinct_original.is_some())
        && matches!(
            file_ext.to_ascii_lowercase().as_str(),
            "flac" | "ogg" | "oga" | "opus" | "spx"
        )
    {
        after.original_composer = distinct_original;
    }
    after
}

struct DiscoveredGroup {
    source_dir: PathBuf,
    files: Vec<PathBuf>,
    local_cover: Option<PathBuf>,
}

fn discover_incoming_groups(
    sources: &[PathBuf],
    clutter: &[String],
) -> Result<Vec<DiscoveredGroup>, ImportError> {
    let clutter_set: HashSet<String> = clutter.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut covers: HashMap<PathBuf, (u8, PathBuf)> = HashMap::new();

    for source in sources {
        if !source.exists() {
            return Err(ImportError::InvalidSource(source.clone()));
        }
        if source.is_file() {
            if is_audio_path(source) {
                let abs = fs::canonicalize(source)?;
                let parent = abs
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                by_dir.entry(parent).or_default().push(abs);
            }
            continue;
        }

        let walker = WalkBuilder::new(source)
            .hidden(true)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .build();
        for entry in walker.flatten() {
            let Some(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && clutter_set.contains(&name.to_ascii_lowercase())
            {
                continue;
            }
            let Ok(abs) = fs::canonicalize(path) else {
                continue;
            };
            let parent = abs
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            if let Some(prio) = cover_priority(&abs) {
                let replace = covers.get(&parent).is_none_or(|(best_prio, best_path)| {
                    prio < *best_prio || (prio == *best_prio && abs < *best_path)
                });
                if replace {
                    covers.insert(parent, (prio, abs));
                }
                continue;
            }
            if is_audio_path(&abs) {
                by_dir.entry(parent).or_default().push(abs);
            }
        }
    }

    let groups = by_dir
        .into_iter()
        .map(|(dir, mut files)| {
            files.sort();
            let local_cover = covers.remove(&dir).map(|(_, p)| p);
            DiscoveredGroup {
                source_dir: dir,
                files,
                local_cover,
            }
        })
        .collect();
    Ok(groups)
}

fn resolve_cover_art(
    group: &IncomingGroup,
    release_mbid: Option<&str>,
    fetch_art: bool,
    http: Option<&dyn HttpTransport>,
) -> Option<CoverArt> {
    // Prefer local cover art if already bundled in the incoming folder; otherwise query CAA.
    if let Some(local) = &group.local_cover
        && let Ok(bytes) = fs::read(local)
    {
        let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            "image/png"
        } else {
            "image/jpeg"
        };
        return Some(CoverArt {
            bytes,
            mime_type: mime.to_string(),
        });
    }
    if fetch_art
        && let (Some(mbid), Some(transport)) = (release_mbid, http)
        && let Ok(Some(art)) = CoverArtClient::new(transport).fetch_front(mbid)
    {
        return Some(art);
    }
    None
}

fn infer_release_idiom(release: &CatalogRelease, attrs: &BTreeMap<String, String>) -> Idiom {
    if attrs.contains_key("soundtrack") {
        return Idiom::Score;
    }
    if let Some(hint) = release.idiom_hint {
        return hint;
    }
    if release.tracks.iter().any(|t| t.work.is_some()) {
        return Idiom::Classical;
    }
    Idiom::Album
}

fn compute_dest_rel_path(
    mode: ImportMode,
    root: &Path,
    src_abs: &Path,
    planned_rel: &str,
) -> Result<String, ImportError> {
    if mode == ImportMode::InPlace {
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let rel = src_abs
            .strip_prefix(&canon_root)
            .map_err(|_| ImportError::InvalidSource(src_abs.to_path_buf()))?;
        return Ok(rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"));
    }
    Ok(planned_rel.to_string())
}

fn place_incoming_file(mode: ImportMode, src: &Path, dst: &Path) -> io::Result<()> {
    if mode == ImportMode::InPlace {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match mode {
        ImportMode::Reflink => {
            reflink_copy::reflink_or_copy(src, dst)?;
            Ok(())
        }
        ImportMode::Copy => {
            fs::copy(src, dst)?;
            Ok(())
        }
        ImportMode::Move => match fs::rename(src, dst) {
            Ok(()) => Ok(()),
            Err(err)
                if err.kind() == io::ErrorKind::CrossesDevices
                    || err.raw_os_error() == Some(18) =>
            {
                fs::copy(src, dst)?;
                fs::remove_file(src)?;
                Ok(())
            }
            Err(err) => Err(err),
        },
        ImportMode::InPlace => Ok(()),
    }
}

fn write_folder_cover(
    root: &Path,
    dest_dir: &str,
    art_filename: &str,
    cover: Option<&CoverArt>,
    wrote_dirs: &mut HashSet<String>,
    undo_ops: &mut Vec<UndoOp>,
) -> io::Result<Option<String>> {
    let Some(art) = cover else {
        return Ok(None);
    };
    let file_name = format!("{art_filename}.{}", art.extension());
    let art_rel = if dest_dir.is_empty() {
        file_name
    } else {
        format!("{dest_dir}/{file_name}")
    };
    if wrote_dirs.insert(dest_dir.to_string()) {
        let art_abs = root.join(&art_rel);
        if !art_abs.exists() {
            if let Some(parent) = art_abs.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&art_abs, &art.bytes)?;
            undo_ops.push(UndoOp::ImportCover {
                rel_path: art_rel.clone(),
            });
        }
    }
    Ok(Some(art_rel))
}

fn index_placed_file(
    store: &mut Store,
    dest_abs: &Path,
    rel_path: String,
    art_path: Option<String>,
    provenance_source: ProvenanceSource,
    provenance_confidence: Option<f64>,
    now_secs: i64,
) -> Result<(i64, i64), ImportError> {
    let meta = fs::metadata(dest_abs)?;
    let size_bytes = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let head_hash = compute_head_hash(dest_abs, size_bytes)?;
    let raw = read_tags(dest_abs)?;
    let scanned = into_scanned_track(rel_path, size_bytes, mtime_secs, head_hash, art_path, raw);
    let ids = store.upsert_imported_track(
        &scanned,
        provenance_source,
        provenance_confidence,
        now_secs,
    )?;
    Ok(ids)
}

fn serialize_ops(ops: &[UndoOp]) -> Result<Vec<(String, String)>, ImportError> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        out.push((op.kind().to_string(), serde_json::to_string(op)?));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathPreset;
    use crate::ops::apply_undo;
    use crate::provider::HttpResponse;
    use crate::query::Query;
    use crate::store::ListOptions;
    use crate::tags::tests::write_minimal_flac;
    use lofty::config::WriteOptions;
    use lofty::prelude::{Accessor, ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use tempfile::TempDir;

    struct MockHttp {
        routes: HashMap<String, HttpResponse>,
    }

    impl HttpTransport for MockHttp {
        fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
            for (needle, resp) in &self.routes {
                if url.contains(needle) {
                    return Ok(resp.clone());
                }
            }
            Ok(HttpResponse {
                status: 404,
                content_type: None,
                body: Vec::new(),
            })
        }
    }

    fn make_incoming_flac(path: &Path, title: &str, artist: &str, album: &str, track: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        write_minimal_flac(path);
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title(title.to_string());
        tag.set_artist(artist.to_string());
        tag.set_album(album.to_string());
        tag.set_track(track);
        tag.insert_text(ItemKey::AlbumArtist, artist.to_string());
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn non_blocking_batch_auto_applies_high_confidence_and_queues_uncertain_with_undo() {
        let dir = TempDir::new().unwrap();
        let lib_root = dir.path().join("library");
        fs::create_dir_all(&lib_root).unwrap();

        // Album A: clean match for MusicBrainz release
        let album_a = dir.path().join("incoming/tyranny");
        make_incoming_flac(
            &album_a.join("01.flac"),
            "Terratus",
            "Justin E. Bell",
            "Tyranny Official Soundtrack",
            1,
        );

        // Album B: obscure release with no MusicBrainz hit -> parks in review queue
        let album_b = dir.path().join("incoming/obscure_demo");
        make_incoming_flac(
            &album_b.join("01.flac"),
            "Unreleased Sketch",
            "Unknown Indie",
            "Midnight Tape",
            1,
        );

        let mut routes = HashMap::new();
        routes.insert(
            "release/?query=".to_string(),
            HttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: br#"{"releases":[{"id":"mb-tyranny-1"}]}"#.to_vec(),
            },
        );
        routes.insert(
            "release/mb-tyranny-1?".to_string(),
            HttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: br#"{
                    "id": "mb-tyranny-1",
                    "title": "Tyranny Official Soundtrack",
                    "date": "2016-11-10",
                    "artist-credit": [{"name": "Justin E. Bell", "artist": {"id": "a1", "name": "Justin E. Bell"}}],
                    "release-group": {
                        "id": "rg-1",
                        "primary-type": "Album",
                        "secondary-types": ["Soundtrack"],
                        "first-release-date": "2016-11-10"
                    },
                    "label-info": [{"catalog-number": "OBS-01", "label": {"name": "Obsidian"}}],
                    "media": [{
                        "position": 1,
                        "tracks": [{
                            "id": "t1",
                            "position": 1,
                            "title": "Terratus",
                            "length": 1000,
                            "recording": {
                                "id": "rec-1",
                                "relations": [
                                    {"type": "vocal", "attributes": ["vocals"], "artist": {"id": "a2", "name": "Joanne Hogg"}}
                                ]
                            }
                        }]
                    }]
                }"#
                .to_vec(),
            },
        );
        // Fake JPEG bytes for Cover Art Archive
        routes.insert(
            "coverartarchive.org/release/mb-tyranny-1/front-1200".to_string(),
            HttpResponse {
                status: 200,
                content_type: Some("image/jpeg".into()),
                body: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
            },
        );
        let mock = MockHttp { routes };

        let mut store = Store::open_in_memory().unwrap();
        let mut config = Config::default();
        config.library.root = lib_root.clone();
        config.library.preset = PathPreset::NasDepth5;
        config.library.asciify_paths = true;

        let mut opts = ImportOptions::from_config(&config);
        opts.fingerprint = false;
        opts.extra_attrs = vec![AttrEdit::parse_set("soundtrack=game").unwrap()];

        let report = import_paths(
            &mut store,
            &config,
            &lib_root,
            &[album_a.clone(), album_b.clone()],
            &opts,
            Some(&mock),
        )
        .unwrap();

        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        // Tyranny auto-applied; Midnight Tape parked cleanly in review queue!
        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.queued.len(), 1);
        assert_eq!(report.queued[0].reason, "low_confidence");

        let dest_flac =
            lib_root.join("Soundtracks/Games/T/Tyranny Official Soundtrack/01 Terratus.flac");
        let dest_cover = lib_root.join("Soundtracks/Games/T/Tyranny Official Soundtrack/cover.jpg");
        assert!(dest_flac.is_file());
        assert!(dest_cover.is_file());
        // Source files untouched under reflink/copy default!
        assert!(album_a.join("01.flac").is_file());

        // Credits and MBIDs written to disk and queryable in SQLite!
        let hits = store
            .query_tracks(
                &Query::parse("sung:joanne soundtrack:game provenance:mb").unwrap(),
                &ListOptions::default(),
            )
            .unwrap();
        assert_eq!(hits.len(), 1);

        // Resolve queued obscure album as-is via review!
        let review_id = report.queued[0].review_id.unwrap();
        let as_is = apply_review_as_is(&mut store, &config, &lib_root, review_id, &[]).unwrap();
        assert_eq!(as_is.provenance, ProvenanceSource::Local);
        assert!(list_reviews(&store, false).unwrap().is_empty());

        // Undo the as-is import and the Tyranny import cleanly!
        apply_undo(&mut store, &lib_root, None).unwrap();
        apply_undo(&mut store, &lib_root, None).unwrap();
        assert!(!dest_flac.exists());
        assert!(!dest_cover.exists());
        assert!(
            store
                .query_tracks(&Query::parse("").unwrap(), &ListOptions::default())
                .unwrap()
                .is_empty()
        );
    }

    fn incoming_group(dir: &Path, names: &[&str]) -> IncomingGroup {
        let files = names
            .iter()
            .map(|name| {
                let abs_path = dir.join(name);
                let raw = read_tags(&abs_path).unwrap();
                IncomingFileSummary {
                    abs_path,
                    file_name: (*name).to_string(),
                    title: raw.title,
                    artist: raw.artist,
                    album: raw.album,
                    album_artist: raw.album_artist,
                    disc_number: raw.disc_number,
                    track_number: raw.track_number,
                    year: raw.year,
                    length_ms: raw.length_ms,
                    mb_release_id: None,
                    mb_recording_id: None,
                    acoustid_id: None,
                    fingerprint: None,
                }
            })
            .collect();
        IncomingGroup {
            source_dir: dir.to_path_buf(),
            files,
            local_cover: None,
        }
    }

    fn catalog_track(number: u32, title: &str) -> CatalogTrack {
        CatalogTrack {
            disc_number: 1,
            disc_total: 1,
            track_number: number,
            track_total: 2,
            title: title.to_string(),
            artist: "Justin E. Bell".to_string(),
            artists: vec!["Justin E. Bell".to_string()],
            mb_artist_ids: Vec::new(),
            length_ms: Some(90_000),
            mb_recording_id: None,
            mb_track_id: None,
            work: None,
            mb_work_id: None,
            work_composer: None,
            isrc: None,
            credits: Vec::new(),
        }
    }

    fn catalog_release(tracks: Vec<CatalogTrack>) -> CatalogRelease {
        CatalogRelease {
            mb_release_id: "mb-tyranny-1".to_string(),
            mb_release_group_id: Some("rg-1".to_string()),
            title: "Tyranny (Original Soundtrack)".to_string(),
            album_artist: "Justin E. Bell".to_string(),
            album_artists: vec!["Justin E. Bell".to_string()],
            mb_album_artist_ids: Vec::new(),
            year: Some(2016),
            release_date: None,
            original_year: Some(2016),
            original_release_date: None,
            label: Some("Obsidian".to_string()),
            catalog_number: Some("OBS-01".to_string()),
            country: None,
            idiom_hint: None,
            tracks,
            source: ProvenanceSource::MusicBrainz,
        }
    }

    struct QueuedReview {
        _dir: TempDir,
        root: PathBuf,
        source_dir: PathBuf,
        config: Config,
        store: Store,
        review_id: i64,
    }

    /// A two-track release waiting in the review queue with one candidate that pairs both
    /// files. In-place items live inside the library, the others outside it.
    fn queue_review(mode: ImportMode) -> QueuedReview {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("library");
        let source_dir = if mode == ImportMode::InPlace {
            root.join("inbox/tyranny")
        } else {
            dir.path().join("incoming/tyranny")
        };
        fs::create_dir_all(&root).unwrap();
        make_incoming_flac(
            &source_dir.join("01 terratus.flac"),
            "terratus",
            "justin bell",
            "tyranny",
            1,
        );
        make_incoming_flac(
            &source_dir.join("02 second.flac"),
            "second",
            "justin bell",
            "tyranny",
            2,
        );
        let group = incoming_group(&source_dir, &["01 terratus.flac", "02 second.flac"]);
        let release = catalog_release(vec![
            catalog_track(1, "Terratus"),
            catalog_track(2, "Second"),
        ]);
        let candidate = score_candidate(&group, release);
        assert_eq!(candidate.mappings.len(), 2, "both files pair");
        let payload = ReviewItemPayload {
            group,
            candidates: vec![candidate],
            mode,
            extra_attrs: Vec::new(),
        };

        let mut store = Store::open_in_memory().unwrap();
        let mut config = Config::default();
        config.library.root = root.clone();
        config.library.preset = PathPreset::NasDepth5;
        config.library.asciify_paths = true;
        let review_id = store
            .enqueue_review(
                &source_dir.display().to_string(),
                "low_confidence",
                Some(0.8),
                &serde_json::to_string(&payload).unwrap(),
                unix_now_secs(),
            )
            .unwrap();
        QueuedReview {
            _dir: dir,
            root,
            source_dir,
            config,
            store,
            review_id,
        }
    }

    fn library_is_empty(fx: &QueuedReview) -> bool {
        fx.store
            .query_tracks(&Query::parse("").unwrap(), &ListOptions::default())
            .unwrap()
            .is_empty()
            && fx.store.load_all_present_releases().unwrap().is_empty()
    }

    #[test]
    fn plan_matches_what_applying_the_candidate_does() {
        let mut fx = queue_review(ImportMode::Reflink);
        let (_, payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        let tags = IncomingTags::read(&payload.group);
        let before: Vec<TagSnapshot> = tags.0.iter().map(|t| t.clone().unwrap()).collect();
        let mut library = fx.store.load_all_present_releases().unwrap();
        let plan =
            plan_candidate_import(&mut library, &fx.config, &fx.root, &payload, 0, &[], &tags)
                .unwrap();
        assert!(
            library.is_empty(),
            "the library snapshot comes back as it was"
        );
        assert_eq!(
            fs::read_dir(&fx.root).unwrap().count(),
            0,
            "planning writes nothing"
        );

        let summary = apply_review_candidate(
            &mut fx.store,
            &fx.config,
            &fx.root,
            fx.review_id,
            0,
            &[],
            None,
        )
        .unwrap();

        for (i, planned) in plan.files.iter().enumerate() {
            let dest = planned.dest.as_ref().expect("both files pair");
            assert!(!dest.replaces);
            let landed = fx.root.join(&dest.rel_path);
            assert!(landed.is_file(), "{} should exist", landed.display());
            let after = snapshot_tags(&landed).unwrap();
            assert_eq!(
                TagSnapshot::diff(&before[i], &after),
                planned.tag_changes,
                "file {i}: the preview lists exactly the tags the import changed"
            );
        }
        assert!(!plan.files[0].tag_changes.is_empty());
        assert_eq!(plan.dest_dir(), Some(summary.dest_dir.as_str()));
    }

    #[test]
    fn as_is_plan_matches_where_the_files_land_and_changes_no_tags() {
        let mut fx = queue_review(ImportMode::Copy);
        let (_, payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        let mut library = fx.store.load_all_present_releases().unwrap();
        let plan = plan_as_is_import(&mut library, &fx.config, &fx.root, &payload, &[]).unwrap();

        apply_review_as_is(&mut fx.store, &fx.config, &fx.root, fx.review_id, &[]).unwrap();

        for planned in &plan.files {
            let dest = planned.dest.as_ref().unwrap();
            assert!(fx.root.join(&dest.rel_path).is_file());
            assert!(planned.tag_changes.is_empty());
        }
    }

    #[test]
    fn plan_flags_files_the_candidate_leaves_behind_and_files_it_would_replace() {
        let fx = queue_review(ImportMode::Copy);
        let (_, mut payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        // Only the first file pairs with the candidate.
        payload.candidates[0].mappings.truncate(1);
        let tags = IncomingTags::read(&payload.group);
        let mut library = fx.store.load_all_present_releases().unwrap();
        let first =
            plan_candidate_import(&mut library, &fx.config, &fx.root, &payload, 0, &[], &tags)
                .unwrap();
        assert!(first.files[0].dest.is_some());
        assert!(
            first.files[1].dest.is_none(),
            "an unpaired file stays behind"
        );
        assert!(first.files[1].tag_changes.is_empty());

        // A file already at the destination is reported as replaced.
        let rel = first.files[0].dest.as_ref().unwrap().rel_path.clone();
        fs::create_dir_all(fx.root.join(&rel).parent().unwrap()).unwrap();
        fs::write(fx.root.join(&rel), b"old").unwrap();
        let second =
            plan_candidate_import(&mut library, &fx.config, &fx.root, &payload, 0, &[], &tags)
                .unwrap();
        assert!(second.files[0].dest.as_ref().unwrap().replaces);
    }

    #[test]
    fn plan_names_files_whose_tags_cannot_be_read() {
        let fx = queue_review(ImportMode::Copy);
        let (_, payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        fs::remove_file(fx.source_dir.join("02 second.flac")).unwrap();
        let tags = IncomingTags::read(&payload.group);
        let mut library = Vec::new();
        let plan =
            plan_candidate_import(&mut library, &fx.config, &fx.root, &payload, 0, &[], &tags)
                .unwrap();
        assert!(plan.files[0].unreadable.is_none());
        assert!(!plan.files[0].tag_changes.is_empty());
        assert!(plan.files[1].unreadable.is_some());
        assert!(plan.files[1].tag_changes.is_empty());
    }

    #[test]
    fn catalog_tag_changes_report_only_fields_the_write_alters() {
        let before = TagSnapshot {
            title: Some("Terratus".to_string()),
            artist: Some("Justin E. Bell".to_string()),
            album_artist: Some("Justin E. Bell".to_string()),
            album: Some("Tyranny".to_string()),
            track_number: Some(1),
            year: Some(2016),
            genre: Some("Soundtrack".to_string()),
            ..TagSnapshot::default()
        };
        let mut release = catalog_release(vec![catalog_track(1, "Terratus")]);
        let changes = catalog_tag_changes(&before, &release, &release.tracks[0], "flac");
        let fields: Vec<&str> = changes.iter().map(|c| c.field.as_str()).collect();
        assert_eq!(
            fields,
            [
                "album",
                "original_year",
                "track_total",
                "disc_number",
                "disc_total",
                "label",
                "catalog_number"
            ]
        );
        assert_eq!(changes[0].before.as_deref(), Some("Tyranny"));
        assert_eq!(
            changes[0].after.as_deref(),
            Some("Tyranny (Original Soundtrack)")
        );

        // Straight recording (work_composer matches COMPOSER) must NOT emit original_composer,
        // and must clear a stale ORIGINAL_COMPOSER on Vorbis-style files.
        release.tracks[0].credits.push(crate::model::Credit {
            name: "Justin E. Bell".to_string(),
            role: CreditRole::Composer,
            instrument: None,
            mb_artist_id: None,
        });
        release.tracks[0].work_composer = Some("Justin E. Bell".to_string());
        let straight = catalog_tag_changes(&before, &release, &release.tracks[0], "FLAC");
        assert!(straight.iter().any(|c| c.field == "composer"));
        assert!(!straight.iter().any(|c| c.field == "original_composer"));

        let mut stale_before = before.clone();
        stale_before.original_composer = Some("Justin E. Bell".to_string());
        let cleared_flac = catalog_tag_changes(&stale_before, &release, &release.tracks[0], "FLAC");
        assert!(cleared_flac.iter().any(|c| {
            c.field == "original_composer"
                && c.before.as_deref() == Some("Justin E. Bell")
                && c.after.is_none()
        }));
        let kept_mp3 = catalog_tag_changes(&stale_before, &release, &release.tracks[0], "mp3");
        assert!(!kept_mp3.iter().any(|c| c.field == "original_composer"));

        // Distinct original composer (arrangement) goes into Vorbis-style files only.
        release.tracks[0].work_composer = Some("Bach".to_string());
        let flac = catalog_tag_changes(&before, &release, &release.tracks[0], "FLAC");
        let mp3 = catalog_tag_changes(&before, &release, &release.tracks[0], "mp3");
        assert!(flac.iter().any(|c| c.field == "composer"));
        assert!(flac.iter().any(|c| c.field == "original_composer"));
        assert!(mp3.iter().any(|c| c.field == "composer"));
        assert!(!mp3.iter().any(|c| c.field == "original_composer"));

        // Refining a 4-digit year to a full ISO date reports a release_date diff.
        release.release_date = Some("2016-11-10".to_string());
        let dated = catalog_tag_changes(&before, &release, &release.tracks[0], "flac");
        assert!(dated.iter().any(|c| {
            c.field == "release_date"
                && c.before.as_deref() == Some("2016")
                && c.after.as_deref() == Some("2016-11-10")
        }));
    }

    #[test]
    fn tag_change_summary_pulls_out_changes_every_written_file_shares() {
        let change = |field: &str, before: &str, after: &str| TagFieldDiff {
            field: field.to_string(),
            before: Some(before.to_string()),
            after: Some(after.to_string()),
        };
        let written = |changes: Vec<TagFieldDiff>| PlannedFile {
            dest: Some(PlannedDest {
                rel_path: "A/b.flac".to_string(),
                replaces: false,
            }),
            tag_changes: changes,
            unreadable: None,
        };
        let plan = ImportPlan {
            mode: ImportMode::Copy,
            files: vec![
                written(vec![
                    change("album", "Tyranny", "Tyranny (OST)"),
                    change("title", "terratus", "Terratus"),
                ]),
                PlannedFile {
                    dest: None,
                    tag_changes: Vec::new(),
                    unreadable: None,
                },
                written(vec![
                    change("album", "Tyranny", "Tyranny (OST)"),
                    change("title", "second", "Second"),
                ]),
                written(vec![change("album", "Tyranny", "Tyranny (OST)")]),
            ],
        };
        let summary = plan.tag_change_summary();
        assert_eq!(
            summary.shared,
            vec![change("album", "Tyranny", "Tyranny (OST)")]
        );
        assert_eq!(summary.shared_files, 3, "files left behind are not counted");
        let titles: Vec<usize> = summary.per_file.iter().map(|(i, _)| *i).collect();
        assert_eq!(titles, [0, 2], "a file with nothing left over is dropped");

        // With one written file nothing is "shared": its changes are all its own.
        let single = ImportPlan {
            mode: ImportMode::Copy,
            files: vec![written(vec![change("album", "Tyranny", "Tyranny (OST)")])],
        };
        let summary = single.tag_change_summary();
        assert!(summary.shared.is_empty());
        assert_eq!(summary.per_file.len(), 1);
    }

    #[test]
    fn merge_attrs_keeps_one_value_per_key() {
        let attrs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let merged = merge_attrs(
            &attrs(&[("soundtrack", "game"), ("mood", "rainy")]),
            &attrs(&[("Soundtrack", "score"), ("era", "90s")]),
        );
        assert_eq!(
            merged,
            attrs(&[("soundtrack", "score"), ("mood", "rainy"), ("era", "90s")])
        );
    }

    #[test]
    fn release_attrs_are_journaled_only_when_they_change() {
        let mut fx = queue_review(ImportMode::Copy);
        apply_review_as_is(&mut fx.store, &fx.config, &fx.root, fx.review_id, &[]).unwrap();
        let release_id = fx.store.load_all_present_releases().unwrap()[0].id;
        let attrs = |value: &str| BTreeMap::from([("mood".to_string(), value.to_string())]);

        let mut ops = Vec::new();
        set_release_attrs(&fx.store, release_id, &attrs("rainy"), &mut ops).unwrap();
        assert_eq!(
            ops,
            [UndoOp::SetReleaseAttr {
                release_id,
                key: "mood".to_string(),
                before: None,
                after: Some("rainy".to_string()),
            }]
        );

        ops.clear();
        set_release_attrs(&fx.store, release_id, &attrs("rainy"), &mut ops).unwrap();
        assert!(ops.is_empty(), "an unchanged value records nothing");

        set_release_attrs(&fx.store, release_id, &attrs("sunny"), &mut ops).unwrap();
        assert_eq!(
            ops,
            [UndoOp::SetReleaseAttr {
                release_id,
                key: "mood".to_string(),
                before: Some("rainy".to_string()),
                after: Some("sunny".to_string()),
            }]
        );
    }

    #[test]
    fn undoing_a_review_apply_reopens_the_item_and_restores_the_library() {
        let mut fx = queue_review(ImportMode::Reflink);
        let source = fx.source_dir.join("01 terratus.flac");
        let source_bytes = fs::read(&source).unwrap();
        let attrs = [("soundtrack".to_string(), "game".to_string())];

        let summary = apply_review_candidate(
            &mut fx.store,
            &fx.config,
            &fx.root,
            fx.review_id,
            0,
            &attrs,
            None,
        )
        .unwrap();
        assert!(list_reviews(&fx.store, false).unwrap().is_empty());
        assert!(!library_is_empty(&fx));

        apply_undo(&mut fx.store, &fx.root, summary.batch_id).unwrap();

        // Pending again, candidates intact, so the surface can offer the same choices.
        let (row, payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        assert_eq!(row.status, "pending");
        assert_eq!(payload.candidates.len(), 1);
        assert_eq!(list_reviews(&fx.store, false).unwrap().len(), 1);
        // The library is back to empty: no rows, no files, no leftover folders.
        assert!(library_is_empty(&fx));
        assert_eq!(fs::read_dir(&fx.root).unwrap().count(), 0);
        assert_eq!(fs::read(&source).unwrap(), source_bytes);

        // And the item applies again, this time as-is.
        apply_review_as_is(&mut fx.store, &fx.config, &fx.root, fx.review_id, &[]).unwrap();
        assert!(list_reviews(&fx.store, false).unwrap().is_empty());
        assert!(!library_is_empty(&fx));
    }

    #[test]
    fn undoing_an_as_is_review_apply_reopens_the_item_too() {
        let mut fx = queue_review(ImportMode::Copy);
        let summary =
            apply_review_as_is(&mut fx.store, &fx.config, &fx.root, fx.review_id, &[]).unwrap();
        assert!(list_reviews(&fx.store, false).unwrap().is_empty());

        apply_undo(&mut fx.store, &fx.root, summary.batch_id).unwrap();

        assert_eq!(list_reviews(&fx.store, false).unwrap().len(), 1);
        assert!(library_is_empty(&fx));
    }

    #[test]
    fn undoing_a_moved_review_apply_returns_files_with_their_old_tags() {
        let mut fx = queue_review(ImportMode::Move);
        let source = fx.source_dir.join("01 terratus.flac");
        let original = snapshot_tags(&source).unwrap();

        let summary = apply_review_candidate(
            &mut fx.store,
            &fx.config,
            &fx.root,
            fx.review_id,
            0,
            &[],
            None,
        )
        .unwrap();
        assert!(!source.exists(), "moved into the library");

        apply_undo(&mut fx.store, &fx.root, summary.batch_id).unwrap();

        assert!(source.is_file());
        assert_eq!(
            snapshot_tags(&source).unwrap(),
            original,
            "the retagged file comes back with the tags it had"
        );
        assert_eq!(list_reviews(&fx.store, false).unwrap().len(), 1);
        assert!(library_is_empty(&fx));
        assert_eq!(fs::read_dir(&fx.root).unwrap().count(), 0);
    }

    #[test]
    fn undoing_a_moved_review_apply_takes_out_the_cover_it_embedded() {
        let mut fx = queue_review(ImportMode::Move);
        let cover = fx.source_dir.join("cover.jpg");
        fs::write(&cover, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]).unwrap();
        let (row, mut payload) = load_review_payload(&fx.store, fx.review_id).unwrap();
        payload.group.local_cover = Some(cover);
        fx.store
            .update_review_payload(
                fx.review_id,
                &row.reason,
                row.best_score,
                &serde_json::to_string(&payload).unwrap(),
                unix_now_secs(),
            )
            .unwrap();
        let source = fx.source_dir.join("01 terratus.flac");
        assert!(!has_front_cover(&source).unwrap());

        let summary = apply_review_candidate(
            &mut fx.store,
            &fx.config,
            &fx.root,
            fx.review_id,
            0,
            &[],
            None,
        )
        .unwrap();
        let landed = fx.store.load_all_present_releases().unwrap()[0].tracks[0]
            .rel_path
            .clone();
        assert!(has_front_cover(&fx.root.join(landed)).unwrap());

        apply_undo(&mut fx.store, &fx.root, summary.batch_id).unwrap();

        assert!(source.is_file());
        assert!(
            !has_front_cover(&source).unwrap(),
            "the file comes back without the cover the import embedded"
        );
        assert_eq!(fs::read_dir(&fx.root).unwrap().count(), 0);
    }

    #[test]
    fn undoing_an_in_place_review_apply_restores_the_tags_it_rewrote() {
        let mut fx = queue_review(ImportMode::InPlace);
        let file = fx.source_dir.join("01 terratus.flac");
        let original = snapshot_tags(&file).unwrap();

        let summary = apply_review_candidate(
            &mut fx.store,
            &fx.config,
            &fx.root,
            fx.review_id,
            0,
            &[],
            None,
        )
        .unwrap();
        assert_ne!(snapshot_tags(&file).unwrap(), original);

        apply_undo(&mut fx.store, &fx.root, summary.batch_id).unwrap();

        assert!(file.is_file(), "an in-place file never moves");
        assert_eq!(snapshot_tags(&file).unwrap(), original);
        assert_eq!(list_reviews(&fx.store, false).unwrap().len(), 1);
        assert!(library_is_empty(&fx));
    }

    #[test]
    fn a_skipped_review_item_can_be_reopened_but_a_pending_one_cannot() {
        let mut fx = queue_review(ImportMode::Copy);
        assert!(matches!(
            reopen_review_item(&mut fx.store, fx.review_id),
            Err(ImportError::ReviewNotSkipped(_, _))
        ));

        skip_review_item(&mut fx.store, fx.review_id).unwrap();
        assert!(list_reviews(&fx.store, false).unwrap().is_empty());

        reopen_review_item(&mut fx.store, fx.review_id).unwrap();
        assert_eq!(list_reviews(&fx.store, false).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn post_import_hook_runs_on_apply_and_skips_dry_run_and_queued_only() {
        let dir = TempDir::new().unwrap();
        let lib_root = dir.path().join("library");
        let incoming = dir.path().join("incoming/tyranny");
        fs::create_dir_all(&lib_root).unwrap();
        make_incoming_flac(
            &incoming.join("01.flac"),
            "Terratus",
            "Justin E. Bell",
            "Tyranny",
            1,
        );

        let log_file = dir.path().join("post_import.log");
        let mut store = Store::open_in_memory().unwrap();
        let mut config = Config::default();
        config.library.root = lib_root.clone();
        config.hooks.insert(
            "post_import".to_string(),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"printf '%s|%s|%s|%s\n' "$CLIO_HOOK" "$CLIO_CHANGED_COUNT" "$CLIO_BATCH_ID" "$(cat)" >> "$1""#
                    .to_string(),
                "sh".to_string(),
                log_file.display().to_string(),
            ],
        );

        // 1. Dry-run import must NOT run post_import.
        let mut dry_opts = ImportOptions::from_config(&config);
        dry_opts.no_autotag = true;
        dry_opts.dry_run = true;
        let dry_report = import_paths(
            &mut store,
            &config,
            &lib_root,
            std::slice::from_ref(&incoming),
            &dry_opts,
            None,
        )
        .unwrap();
        assert_eq!(dry_report.imported.len(), 1);
        assert!(!log_file.exists());

        // 2. Offline import that only queues for review (0 imported) must NOT run post_import.
        let mut queue_opts = ImportOptions::from_config(&config);
        queue_opts.offline = true;
        queue_opts.fingerprint = false;
        let queue_report = import_paths(
            &mut store,
            &config,
            &lib_root,
            std::slice::from_ref(&incoming),
            &queue_opts,
            None,
        )
        .unwrap();
        assert_eq!(queue_report.imported.len(), 0);
        assert_eq!(queue_report.queued.len(), 1);
        assert!(!log_file.exists());

        // 3. Resolving the queued item via apply_review_as_is MUST run post_import.
        let review_id = queue_report.queued[0].review_id.unwrap();
        let summary = apply_review_as_is(&mut store, &config, &lib_root, review_id, &[]).unwrap();
        assert!(summary.hook_warnings.is_empty());
        let logged = fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(&format!("post_import|1|{}|", summary.batch_id.unwrap())));

        // 4. Direct non-dry-run as-is import MUST run post_import too.
        let incoming2 = dir.path().join("incoming/other");
        make_incoming_flac(
            &incoming2.join("01.flac"),
            "Second",
            "Justin E. Bell",
            "Pillars",
            1,
        );
        let mut apply_opts = ImportOptions::from_config(&config);
        apply_opts.no_autotag = true;
        let report = import_paths(
            &mut store,
            &config,
            &lib_root,
            std::slice::from_ref(&incoming2),
            &apply_opts,
            None,
        )
        .unwrap();
        assert_eq!(report.imported.len(), 1);
        assert!(report.hook_warnings.is_empty());
        let logged2 = fs::read_to_string(&log_file).unwrap();
        assert_eq!(logged2.lines().count(), 2);
    }
}
