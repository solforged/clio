use crate::config::{Config, ImportMode};
use crate::matcher::{
    IncomingFileSummary, IncomingGroup, MatchCandidate, MatchDecision, decide_match,
    score_candidate,
};
use crate::model::{Idiom, Provenance, ProvenanceSource, ReleaseDetail, TrackDetail};
use crate::ops::{AttrEdit, OpsError, UndoOp};
use crate::paths::{PathError, PathOptions, compile_rules, parent_dir, plan_library_paths};
use crate::provider::acoustid::AcoustIdClient;
use crate::provider::coverart::CoverArtClient;
use crate::provider::fingerprint::fingerprint_file;
use crate::provider::musicbrainz::MusicBrainzClient;
use crate::provider::{CatalogRelease, CoverArt, HttpTransport, MetadataProvider, ProviderError};
use crate::store::{ReviewRow, Store, StoreError, unix_now_secs};
use crate::tags::{
    TagError, compute_head_hash, cover_priority, into_scanned_track, is_audio_path, read_tags,
    write_catalog_tags,
};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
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
                });
            } else {
                match commit_as_is(store, config, root, &group, opts.mode, &extra_attr_pairs) {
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

    Ok(ImportReport {
        imported,
        queued,
        errors,
        elapsed_ms: started.elapsed().as_millis() as u64,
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

    let mut attrs = payload.extra_attrs.clone();
    attrs.extend_from_slice(extra_attrs);

    let summary = commit_matched(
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
    )?;
    store.update_review_status(review_id, "applied", unix_now_secs())?;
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
    let mut attrs = payload.extra_attrs.clone();
    attrs.extend_from_slice(extra_attrs);

    let summary = commit_as_is(store, config, root, &payload.group, payload.mode, &attrs)?;
    store.update_review_status(review_id, "applied", unix_now_secs())?;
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
) -> Result<ImportedReleaseSummary, ImportError> {
    let cover = resolve_cover_art(
        group,
        Some(&candidate.release.mb_release_id),
        fetch_art,
        http,
    );

    // Build synthetic ReleaseDetail to compute canonical destinations via the shared path engine.
    let mut r_attrs = BTreeMap::new();
    for (k, v) in extra_attrs {
        r_attrs.insert(k.to_ascii_lowercase(), v.clone());
    }
    let idiom = infer_release_idiom(&candidate.release, &r_attrs);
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

    let synth_release = ReleaseDetail {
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
    };

    let mut all_releases = store.load_all_present_releases()?;
    all_releases.push(synth_release);
    let rules = compile_rules(&config.effective_path_rules())?;
    let path_opts = PathOptions {
        asciify: config.library.asciify_paths,
        per_disc_numbering: config.library.per_disc_numbering,
    };
    let planned_paths = plan_library_paths(&all_releases, &rules, path_opts)?;

    let now = unix_now_secs();
    let mut undo_ops: Vec<UndoOp> = Vec::new();
    let mut release_ids = HashSet::new();
    let mut dest_dir_sample = String::new();
    let mut wrote_cover_dirs: HashSet<String> = HashSet::new();

    for (i, mapping) in candidate.mappings.iter().enumerate() {
        let inc = &group.files[mapping.incoming_index];
        let cat = &candidate.release.tracks[mapping.catalog_index];
        let synth_id = -((i as i64) + 1);
        let rel_path = compute_dest_rel_path(mode, root, &inc.abs_path, &planned_paths[&synth_id])?;
        let dest_abs = root.join(&rel_path);

        place_incoming_file(mode, &inc.abs_path, &dest_abs)?;
        write_catalog_tags(
            &dest_abs,
            &candidate.release,
            cat,
            inc.acoustid_id.as_deref(),
            cover.as_ref(),
            embed_art,
        )?;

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
            rel_path,
            source_path: Some(inc.abs_path.display().to_string()),
            was_moved: mode == ImportMode::Move,
            in_place: mode == ImportMode::InPlace,
        });
    }

    for release_id in release_ids {
        for (k, v) in &r_attrs {
            store.set_release_attr(release_id, k, v)?;
        }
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
    })
}

fn commit_as_is(
    store: &mut Store,
    config: &Config,
    root: &Path,
    group: &IncomingGroup,
    mode: ImportMode,
    extra_attrs: &[(String, String)],
) -> Result<ImportedReleaseSummary, ImportError> {
    let cover = resolve_cover_art(group, None, false, None);
    let mut r_attrs = BTreeMap::new();
    for (k, v) in extra_attrs {
        r_attrs.insert(k.to_ascii_lowercase(), v.clone());
    }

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

    let synth_release = ReleaseDetail {
        id: -1,
        title: album_title.clone(),
        album_artist: album_artist.clone(),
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
    };

    let mut all_releases = store.load_all_present_releases()?;
    all_releases.push(synth_release);
    let rules = compile_rules(&config.effective_path_rules())?;
    let path_opts = PathOptions {
        asciify: config.library.asciify_paths,
        per_disc_numbering: config.library.per_disc_numbering,
    };
    let planned_paths = plan_library_paths(&all_releases, &rules, path_opts)?;

    let now = unix_now_secs();
    let mut undo_ops: Vec<UndoOp> = Vec::new();
    let mut release_ids = HashSet::new();
    let mut dest_dir_sample = String::new();
    let mut wrote_cover_dirs = HashSet::new();

    for (i, inc) in group.files.iter().enumerate() {
        let synth_id = -((i as i64) + 1);
        let rel_path = compute_dest_rel_path(mode, root, &inc.abs_path, &planned_paths[&synth_id])?;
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
        for (k, v) in &r_attrs {
            store.set_release_attr(release_id, k, v)?;
        }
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
    })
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
}
