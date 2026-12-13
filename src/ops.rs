use crate::config::Config;
use crate::paths::{PathError, PathOptions, compile_rules, parent_dir, plan_library_paths};
use crate::query::Query;
use crate::store::{ListOptions, Store, StoreError, UndoBatchInfo, unix_now_secs};
use crate::tags::{
    TagError, TagFieldDiff, TagPatch, TagSnapshot, compute_head_hash, into_scanned_track,
    read_tags, write_tag_snapshot,
};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OpsError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("path rule error: {0}")]
    Path(#[from] PathError),
    #[error("tag error: {0}")]
    Tag(#[from] TagError),
    #[error("filesystem error: {0}")]
    Io(#[from] io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("organize aborted due to {0} path conflict(s)")]
    Conflicts(usize),
    #[error("source file missing on disk: {0}")]
    MissingSource(PathBuf),
    #[error("no changes specified")]
    EmptyPatch,
    #[error("invalid attribute `{0}` (expected `key=value`)")]
    InvalidAttrSpec(String),
    #[error("no undoable batch found")]
    NoUndoBatch,
    #[error("batch #{0} was already undone")]
    AlreadyUndone(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UndoOp {
    MoveFile {
        track_id: i64,
        release_id: i64,
        from_rel: String,
        to_rel: String,
    },
    MoveCover {
        release_id: i64,
        from_rel: String,
        to_rel: String,
    },
    WriteTags {
        track_id: i64,
        rel_path: String,
        before: Box<TagSnapshot>,
        after: Box<TagSnapshot>,
    },
    SetTrackAttr {
        track_id: i64,
        key: String,
        before: Option<String>,
        after: Option<String>,
    },
    SetReleaseAttr {
        release_id: i64,
        key: String,
        before: Option<String>,
        after: Option<String>,
    },
    ImportTrack {
        track_id: i64,
        rel_path: String,
        source_path: Option<String>,
        was_moved: bool,
        in_place: bool,
    },
    ImportCover {
        rel_path: String,
    },
    /// Takes out the front cover an import embedded into a file it retagged in place (a moved
    /// or in-place import), which had none before.
    RemoveEmbeddedCover {
        rel_path: String,
    },
    /// Puts the review-queue item an import resolved back to `pending`.
    ReopenReview {
        review_id: i64,
    },
}

impl UndoOp {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MoveFile { .. } => "move_file",
            Self::MoveCover { .. } => "move_cover",
            Self::WriteTags { .. } => "write_tags",
            Self::SetTrackAttr { .. } => "set_track_attr",
            Self::SetReleaseAttr { .. } => "set_release_attr",
            Self::ImportTrack { .. } => "import_track",
            Self::ImportCover { .. } => "import_cover",
            Self::RemoveEmbeddedCover { .. } => "remove_embedded_cover",
            Self::ReopenReview { .. } => "reopen_review",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedMove {
    pub track_id: i64,
    pub release_id: i64,
    pub from_rel: String,
    pub to_rel: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedCoverMove {
    pub release_id: i64,
    pub from_rel: String,
    pub to_rel: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrganizePlan {
    pub moves: Vec<PlannedMove>,
    pub cover_moves: Vec<PlannedCoverMove>,
    pub conflicts: Vec<String>,
    pub unchanged: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    PostImport,
    PostOrganize,
    PostRetag,
}

impl HookEvent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PostImport => "post_import",
            Self::PostOrganize => "post_organize",
            Self::PostRetag => "post_retag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookPayload {
    pub hook: String,
    pub library_root: String,
    pub changed_count: usize,
    pub batch_id: Option<i64>,
    pub batch_ids: Vec<i64>,
    pub paths: Vec<String>,
}

impl HookPayload {
    pub fn new(
        event: HookEvent,
        root: &Path,
        changed_count: usize,
        batch_ids: Vec<i64>,
        paths: Vec<String>,
    ) -> Self {
        let batch_id = batch_ids.last().copied();
        Self {
            hook: event.as_str().to_string(),
            library_root: root.display().to_string(),
            changed_count,
            batch_id,
            batch_ids,
            paths,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookWarning {
    pub hook: String,
    pub command: Vec<String>,
    pub message: String,
}

/// Runs a configured lifecycle hook (`post_import`, `post_organize`, `post_retag`) after a
/// committed non-dry-run mutation.
///
/// Context is passed via both environment variables (`CLIO_HOOK`, `CLIO_LIBRARY_ROOT`,
/// `CLIO_BATCH_ID`, `CLIO_CHANGED_COUNT`) and a JSON [`HookPayload`] written to stdin.
/// Placeholder tokens (`{hook}`, `{root}`, `{count}`, `{batch_id}`) in command arguments are
/// interpolated directly without a shell. Stdout and stderr are captured so hooks never corrupt
/// CLI `--json` output; failures return a [`HookWarning`] rather than rolling back disk state.
pub fn run_hook(config: &Config, event: HookEvent, payload: &HookPayload) -> Option<HookWarning> {
    let raw_cmd = config.hooks.get(event.as_str())?;
    let hook_name = event.as_str().to_string();
    let Some((program, raw_args)) = raw_cmd.split_first() else {
        return Some(HookWarning {
            hook: hook_name,
            command: raw_cmd.clone(),
            message: "hook command is empty".to_string(),
        });
    };
    if program.trim().is_empty() {
        return Some(HookWarning {
            hook: hook_name,
            command: raw_cmd.clone(),
            message: "hook program name is empty".to_string(),
        });
    }

    let expanded_args: Vec<String> = raw_args
        .iter()
        .map(|arg| expand_hook_arg(arg, payload))
        .collect();
    let mut expanded_cmd = Vec::with_capacity(1 + expanded_args.len());
    expanded_cmd.push(program.clone());
    expanded_cmd.extend(expanded_args.iter().cloned());

    let json_bytes = match serde_json::to_vec(payload) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Some(HookWarning {
                hook: hook_name,
                command: expanded_cmd,
                message: format!("failed to serialize hook payload: {err}"),
            });
        }
    };

    let mut cmd = Command::new(program);
    cmd.args(&expanded_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("CLIO_HOOK", &payload.hook)
        .env("CLIO_LIBRARY_ROOT", &payload.library_root)
        .env("CLIO_CHANGED_COUNT", payload.changed_count.to_string());
    match payload.batch_id {
        Some(id) => {
            cmd.env("CLIO_BATCH_ID", id.to_string());
        }
        None => {
            cmd.env_remove("CLIO_BATCH_ID");
        }
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Some(HookWarning {
                hook: hook_name,
                command: expanded_cmd,
                message: format!("failed to spawn `{program}`: {err}"),
            });
        }
    };

    let stdin = child.stdin.take();
    let (stdin_err, wait_res) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> Option<io::Error> {
            let mut stdin = stdin?;
            if let Err(err) = stdin
                .write_all(&json_bytes)
                .and_then(|()| stdin.write_all(b"\n"))
                && err.kind() != io::ErrorKind::BrokenPipe
            {
                return Some(err);
            }
            None
        });
        let wait_res = child.wait_with_output();
        let stdin_err = writer.join().ok().flatten();
        (stdin_err, wait_res)
    });

    match wait_res {
        Ok(output) if output.status.success() => stdin_err.map(|err| HookWarning {
            hook: hook_name,
            command: expanded_cmd,
            message: format!("failed writing hook stdin: {err}"),
        }),
        Ok(output) => {
            let status_desc = match output.status.code() {
                Some(code) => format!("exited with status {code}"),
                None => "terminated by signal".to_string(),
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            let snippet = stderr.trim();
            let message = if snippet.is_empty() {
                status_desc
            } else {
                let first_line = snippet.lines().next().unwrap_or(snippet).trim();
                format!("{status_desc}: {first_line}")
            };
            Some(HookWarning {
                hook: hook_name,
                command: expanded_cmd,
                message,
            })
        }
        Err(err) => Some(HookWarning {
            hook: hook_name,
            command: expanded_cmd,
            message: format!("failed waiting for `{program}`: {err}"),
        }),
    }
}

fn expand_hook_arg(arg: &str, payload: &HookPayload) -> String {
    let batch = payload
        .batch_id
        .map(|id| id.to_string())
        .unwrap_or_default();
    arg.replace("{hook}", &payload.hook)
        .replace("{root}", &payload.library_root)
        .replace("{count}", &payload.changed_count.to_string())
        .replace("{batch_id}", &batch)
}

#[derive(Debug, Clone, Serialize)]
pub struct OrganizeResult {
    pub batch_id: Option<i64>,
    pub moved_tracks: usize,
    pub moved_covers: usize,
    pub unchanged: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_warnings: Vec<HookWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedRetag {
    pub track_id: i64,
    pub rel_path: String,
    pub before: TagSnapshot,
    pub after: TagSnapshot,
    pub diffs: Vec<TagFieldDiff>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetagPlan {
    pub edits: Vec<PlannedRetag>,
    pub unchanged: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetagResult {
    pub batch_id: Option<i64>,
    pub updated_tracks: usize,
    pub unchanged: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_warnings: Vec<HookWarning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrScope {
    Releases,
    Tracks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrEdit {
    pub key: String,
    pub value: Option<String>,
}

impl AttrEdit {
    pub fn parse_set(raw: &str) -> Result<Self, OpsError> {
        let Some((k, v)) = raw.split_once('=') else {
            return Err(OpsError::InvalidAttrSpec(raw.to_string()));
        };
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(OpsError::InvalidAttrSpec(raw.to_string()));
        }
        let trimmed = v.trim();
        let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
        Ok(Self { key, value })
    }

    pub fn unset(key: &str) -> Result<Self, OpsError> {
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(OpsError::InvalidAttrSpec(key));
        }
        Ok(Self { key, value: None })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AttrChange {
    pub scope: String,
    pub entity_id: i64,
    pub label: String,
    pub key: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttrResult {
    pub batch_id: Option<i64>,
    pub changes: Vec<AttrChange>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UndoResult {
    pub batch: UndoBatchInfo,
    pub reverted_ops: usize,
}

pub fn plan_organize(
    store: &Store,
    config: &Config,
    root: &Path,
    query: &Query,
) -> Result<OrganizePlan, OpsError> {
    let opts = ListOptions {
        approx_threshold: config.import.auto_apply_threshold,
        ..Default::default()
    };
    let selected_ids: HashSet<i64> = store
        .query_tracks(query, &opts)?
        .into_iter()
        .map(|t| t.id)
        .collect();

    if selected_ids.is_empty() {
        return Ok(OrganizePlan {
            moves: Vec::new(),
            cover_moves: Vec::new(),
            conflicts: Vec::new(),
            unchanged: 0,
        });
    }

    let all_releases = store.load_all_present_releases()?;
    let rules = compile_rules(&config.effective_path_rules())?;
    let path_opts = PathOptions {
        asciify: config.library.asciify_paths,
        per_disc_numbering: config.library.per_disc_numbering,
    };
    let target_by_track = plan_library_paths(&all_releases, &rules, path_opts)?;

    let mut moves = Vec::new();
    let mut unchanged = 0usize;
    let mut source_set: HashSet<String> = HashSet::new();

    for release in &all_releases {
        for track in &release.tracks {
            if !selected_ids.contains(&track.id) {
                continue;
            }
            let Some(target) = target_by_track.get(&track.id) else {
                continue;
            };
            if target == &track.rel_path {
                unchanged += 1;
            } else {
                source_set.insert(track.rel_path.to_ascii_lowercase());
                moves.push(PlannedMove {
                    track_id: track.id,
                    release_id: release.id,
                    from_rel: track.rel_path.clone(),
                    to_rel: target.clone(),
                });
            }
        }
    }

    let mut conflicts = Vec::new();
    let mut seen_targets = HashSet::new();
    for mv in &moves {
        let target_ci = mv.to_rel.to_ascii_lowercase();
        if !seen_targets.insert(target_ci.clone()) {
            conflicts.push(format!("duplicate destination in plan: {}", mv.to_rel));
            continue;
        }
        let abs_target = root.join(&mv.to_rel);
        // Allow case-only renames or swaps where the destination is one of the plan's own sources.
        if abs_target.exists() && !source_set.contains(&target_ci) {
            conflicts.push(format!(
                "destination already exists on disk: {} (from {})",
                mv.to_rel, mv.from_rel
            ));
        }
    }

    // Move release cover art along when all present tracks in the cover's folder move to one folder.
    let mut cover_moves = Vec::new();
    let move_by_track: HashMap<i64, &PlannedMove> = moves.iter().map(|m| (m.track_id, m)).collect();

    for release in &all_releases {
        let Some(art_rel) = &release.art_path else {
            continue;
        };
        let art_dir = parent_dir(art_rel);
        let tracks_in_art_dir: Vec<&crate::model::TrackDetail> = release
            .tracks
            .iter()
            .filter(|t| parent_dir(&t.rel_path) == art_dir)
            .collect();
        if tracks_in_art_dir.is_empty() {
            continue;
        }
        let dest_dirs: BTreeSet<&str> = tracks_in_art_dir
            .iter()
            .map(|t| match move_by_track.get(&t.id) {
                Some(mv) => parent_dir(&mv.to_rel),
                None => parent_dir(&t.rel_path),
            })
            .collect();
        if dest_dirs.len() == 1 {
            let dest_dir = *dest_dirs.iter().next().unwrap();
            if dest_dir != art_dir {
                let file_name = Path::new(art_rel)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("cover.jpg");
                let to_rel = if dest_dir.is_empty() {
                    file_name.to_string()
                } else {
                    format!("{dest_dir}/{file_name}")
                };
                if root.join(art_rel).exists() && !root.join(&to_rel).exists() {
                    cover_moves.push(PlannedCoverMove {
                        release_id: release.id,
                        from_rel: art_rel.clone(),
                        to_rel,
                    });
                }
            }
        }
    }

    Ok(OrganizePlan {
        moves,
        cover_moves,
        conflicts,
        unchanged,
    })
}

pub fn apply_organize(
    store: &mut Store,
    config: &Config,
    root: &Path,
    plan: &OrganizePlan,
) -> Result<OrganizeResult, OpsError> {
    if !plan.conflicts.is_empty() {
        return Err(OpsError::Conflicts(plan.conflicts.len()));
    }
    if plan.moves.is_empty() && plan.cover_moves.is_empty() {
        return Ok(OrganizeResult {
            batch_id: None,
            moved_tracks: 0,
            moved_covers: 0,
            unchanged: plan.unchanged,
            hook_warnings: Vec::new(),
        });
    }

    for mv in &plan.moves {
        let src = root.join(&mv.from_rel);
        if !src.is_file() {
            return Err(OpsError::MissingSource(src));
        }
    }

    let mut completed_files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut undo_ops: Vec<UndoOp> = Vec::new();
    let mut moved_track_meta: Vec<(i64, String, i64)> = Vec::new();

    // Two-phase staging prevents overwriting a peer source during swaps or case-only renames.
    let target_set: HashSet<String> = plan
        .moves
        .iter()
        .map(|m| m.to_rel.to_ascii_lowercase())
        .collect();
    let mut staged_sources: HashMap<usize, PathBuf> = HashMap::new();
    for (idx, mv) in plan.moves.iter().enumerate() {
        if target_set.contains(&mv.from_rel.to_ascii_lowercase()) {
            let src = root.join(&mv.from_rel);
            let tmp = temp_sibling_path(&src, idx);
            if let Err(err) = move_file_safe(&src, &tmp) {
                rollback_file_moves(&completed_files, root);
                return Err(OpsError::Io(err));
            }
            completed_files.push((src, tmp.clone()));
            staged_sources.insert(idx, tmp);
        }
    }

    for (idx, mv) in plan.moves.iter().enumerate() {
        let orig_src = root.join(&mv.from_rel);
        let active_src = staged_sources
            .get(&idx)
            .cloned()
            .unwrap_or_else(|| orig_src.clone());
        let dst = root.join(&mv.to_rel);
        if let Err(err) = move_file_safe(&active_src, &dst) {
            rollback_file_moves(&completed_files, root);
            return Err(OpsError::Io(err));
        }
        completed_files.push((active_src, dst.clone()));
        let mtime_secs = file_mtime_secs(&dst);
        moved_track_meta.push((mv.track_id, mv.to_rel.clone(), mtime_secs));
        undo_ops.push(UndoOp::MoveFile {
            track_id: mv.track_id,
            release_id: mv.release_id,
            from_rel: mv.from_rel.clone(),
            to_rel: mv.to_rel.clone(),
        });
    }

    for cmv in &plan.cover_moves {
        let src = root.join(&cmv.from_rel);
        let dst = root.join(&cmv.to_rel);
        if !src.is_file() {
            continue;
        }
        if let Err(err) = move_file_safe(&src, &dst) {
            rollback_file_moves(&completed_files, root);
            return Err(OpsError::Io(err));
        }
        completed_files.push((src, dst));
        undo_ops.push(UndoOp::MoveCover {
            release_id: cmv.release_id,
            from_rel: cmv.from_rel.clone(),
            to_rel: cmv.to_rel.clone(),
        });
    }

    for (src, _) in &completed_files {
        prune_empty_ancestors(src.parent(), root);
    }

    let now = unix_now_secs();
    for (track_id, new_rel, mtime_secs) in &moved_track_meta {
        store.update_track_path(*track_id, new_rel, *mtime_secs, now)?;
    }
    for cmv in &plan.cover_moves {
        store.update_release_art_path(cmv.release_id, Some(&cmv.to_rel), now)?;
    }

    let serialized = serialize_undo_ops(&undo_ops)?;
    let summary = format!(
        "organize {} track(s), {} cover(s)",
        plan.moves.len(),
        plan.cover_moves.len()
    );
    let batch_id = store.record_undo_batch("organize", &summary, &serialized, now)?;

    let changed_count = plan.moves.len() + plan.cover_moves.len();
    let changed_paths: Vec<String> = plan
        .moves
        .iter()
        .map(|m| m.to_rel.clone())
        .chain(plan.cover_moves.iter().map(|c| c.to_rel.clone()))
        .collect();
    let payload = HookPayload::new(
        HookEvent::PostOrganize,
        root,
        changed_count,
        vec![batch_id],
        changed_paths,
    );
    let hook_warnings = run_hook(config, HookEvent::PostOrganize, &payload)
        .into_iter()
        .collect();

    Ok(OrganizeResult {
        batch_id: Some(batch_id),
        moved_tracks: plan.moves.len(),
        moved_covers: plan.cover_moves.len(),
        unchanged: plan.unchanged,
        hook_warnings,
    })
}

pub fn plan_retag(
    store: &Store,
    config: &Config,
    root: &Path,
    query: &Query,
    patch: &TagPatch,
) -> Result<RetagPlan, OpsError> {
    if patch.is_empty() {
        return Err(OpsError::EmptyPatch);
    }

    let opts = ListOptions {
        approx_threshold: config.import.auto_apply_threshold,
        ..Default::default()
    };
    let tracks = store.query_tracks(query, &opts)?;

    let mut edits = Vec::new();
    let mut unchanged = 0usize;

    for track in tracks {
        let abs = root.join(&track.rel_path);
        if !abs.is_file() {
            return Err(OpsError::MissingSource(abs));
        }
        let raw = read_tags(&abs)?;
        let before = TagSnapshot::from_raw(&raw);
        let after = patch.apply_to(&before);
        let diffs = TagSnapshot::diff(&before, &after);
        if diffs.is_empty() {
            unchanged += 1;
        } else {
            edits.push(PlannedRetag {
                track_id: track.id,
                rel_path: track.rel_path,
                before,
                after,
                diffs,
            });
        }
    }

    Ok(RetagPlan { edits, unchanged })
}

pub fn apply_retag(
    store: &mut Store,
    config: &Config,
    root: &Path,
    plan: &RetagPlan,
) -> Result<RetagResult, OpsError> {
    if plan.edits.is_empty() {
        return Ok(RetagResult {
            batch_id: None,
            updated_tracks: 0,
            unchanged: plan.unchanged,
            hook_warnings: Vec::new(),
        });
    }

    let mut applied: Vec<&PlannedRetag> = Vec::with_capacity(plan.edits.len());
    for edit in &plan.edits {
        let abs = root.join(&edit.rel_path);
        if let Err(err) = write_tag_snapshot(&abs, &edit.before, &edit.after) {
            for prev in applied.iter().rev() {
                let _ = write_tag_snapshot(&root.join(&prev.rel_path), &prev.after, &prev.before);
            }
            return Err(OpsError::Tag(err));
        }
        applied.push(edit);
    }

    let now = unix_now_secs();
    let mut undo_ops = Vec::with_capacity(plan.edits.len());
    for edit in &plan.edits {
        refresh_track_from_disk(store, root, edit.track_id, &edit.rel_path, now)?;
        undo_ops.push(UndoOp::WriteTags {
            track_id: edit.track_id,
            rel_path: edit.rel_path.clone(),
            before: Box::new(edit.before.clone()),
            after: Box::new(edit.after.clone()),
        });
    }

    let serialized = serialize_undo_ops(&undo_ops)?;
    let summary = format!("retag {} track(s)", plan.edits.len());
    let batch_id = store.record_undo_batch("retag", &summary, &serialized, now)?;

    let changed_paths: Vec<String> = plan.edits.iter().map(|e| e.rel_path.clone()).collect();
    let payload = HookPayload::new(
        HookEvent::PostRetag,
        root,
        plan.edits.len(),
        vec![batch_id],
        changed_paths,
    );
    let hook_warnings = run_hook(config, HookEvent::PostRetag, &payload)
        .into_iter()
        .collect();

    Ok(RetagResult {
        batch_id: Some(batch_id),
        updated_tracks: plan.edits.len(),
        unchanged: plan.unchanged,
        hook_warnings,
    })
}

pub fn apply_attr(
    store: &mut Store,
    config: &Config,
    query: &Query,
    scope: AttrScope,
    edits: &[AttrEdit],
) -> Result<AttrResult, OpsError> {
    if edits.is_empty() {
        return Err(OpsError::EmptyPatch);
    }

    let opts = ListOptions {
        approx_threshold: config.import.auto_apply_threshold,
        ..Default::default()
    };

    let mut changes = Vec::new();
    let mut undo_ops = Vec::new();

    match scope {
        AttrScope::Releases => {
            let releases = store.query_releases(query, &opts)?;
            for rel in releases {
                for edit in edits {
                    let before = store.get_release_attr(rel.id, &edit.key)?;
                    if before == edit.value {
                        continue;
                    }
                    match &edit.value {
                        Some(v) => store.set_release_attr(rel.id, &edit.key, v)?,
                        None => store.delete_release_attr(rel.id, &edit.key)?,
                    }
                    changes.push(AttrChange {
                        scope: "release".to_string(),
                        entity_id: rel.id,
                        label: format!("{} — {}", rel.album_artist, rel.title),
                        key: edit.key.clone(),
                        before: before.clone(),
                        after: edit.value.clone(),
                    });
                    undo_ops.push(UndoOp::SetReleaseAttr {
                        release_id: rel.id,
                        key: edit.key.clone(),
                        before,
                        after: edit.value.clone(),
                    });
                }
            }
        }
        AttrScope::Tracks => {
            let tracks = store.query_tracks(query, &opts)?;
            for track in tracks {
                for edit in edits {
                    let before = store.get_track_attr(track.id, &edit.key)?;
                    if before == edit.value {
                        continue;
                    }
                    match &edit.value {
                        Some(v) => store.set_track_attr(track.id, &edit.key, v)?,
                        None => store.delete_track_attr(track.id, &edit.key)?,
                    }
                    changes.push(AttrChange {
                        scope: "track".to_string(),
                        entity_id: track.id,
                        label: format!("{} - {}", track.artist, track.title),
                        key: edit.key.clone(),
                        before: before.clone(),
                        after: edit.value.clone(),
                    });
                    undo_ops.push(UndoOp::SetTrackAttr {
                        track_id: track.id,
                        key: edit.key.clone(),
                        before,
                        after: edit.value.clone(),
                    });
                }
            }
        }
    }

    if undo_ops.is_empty() {
        return Ok(AttrResult {
            batch_id: None,
            changes,
        });
    }

    let now = unix_now_secs();
    let serialized = serialize_undo_ops(&undo_ops)?;
    let summary = format!("attr {} change(s)", changes.len());
    let batch_id = store.record_undo_batch("attr", &summary, &serialized, now)?;

    Ok(AttrResult {
        batch_id: Some(batch_id),
        changes,
    })
}

pub fn apply_undo(
    store: &mut Store,
    root: &Path,
    batch_id: Option<i64>,
) -> Result<UndoResult, OpsError> {
    let Some((info, records)) = store.load_undo_batch(batch_id)? else {
        return Err(OpsError::NoUndoBatch);
    };
    if info.undone_at.is_some() {
        return Err(OpsError::AlreadyUndone(info.id));
    }

    let now = unix_now_secs();
    let mut ops = Vec::with_capacity(records.len());
    for rec in records {
        let op: UndoOp = serde_json::from_str(&rec.payload_json)?;
        ops.push(op);
    }

    for op in &ops {
        match op {
            UndoOp::MoveFile {
                track_id,
                from_rel,
                to_rel,
                ..
            } => {
                let src = root.join(to_rel);
                let dst = root.join(from_rel);
                if !src.is_file() {
                    return Err(OpsError::MissingSource(src));
                }
                move_file_safe(&src, &dst)?;
                prune_empty_ancestors(src.parent(), root);
                let mtime_secs = file_mtime_secs(&dst);
                store.update_track_path(*track_id, from_rel, mtime_secs, now)?;
            }
            UndoOp::MoveCover {
                release_id,
                from_rel,
                to_rel,
            } => {
                let src = root.join(to_rel);
                let dst = root.join(from_rel);
                if src.is_file() {
                    move_file_safe(&src, &dst)?;
                    prune_empty_ancestors(src.parent(), root);
                }
                store.update_release_art_path(*release_id, Some(from_rel), now)?;
            }
            UndoOp::WriteTags {
                track_id,
                rel_path,
                before,
                after,
            } => {
                let abs = root.join(rel_path);
                if !abs.is_file() {
                    return Err(OpsError::MissingSource(abs));
                }
                write_tag_snapshot(&abs, after, before)?;
                refresh_track_from_disk(store, root, *track_id, rel_path, now)?;
            }
            UndoOp::SetTrackAttr {
                track_id,
                key,
                before,
                ..
            } => match before {
                Some(val) => store.set_track_attr(*track_id, key, val)?,
                None => store.delete_track_attr(*track_id, key)?,
            },
            UndoOp::SetReleaseAttr {
                release_id,
                key,
                before,
                ..
            } => match before {
                Some(val) => store.set_release_attr(*release_id, key, val)?,
                None => store.delete_release_attr(*release_id, key)?,
            },
            UndoOp::ImportTrack {
                track_id,
                rel_path,
                source_path,
                was_moved,
                in_place,
            } => {
                let dst = root.join(rel_path);
                if *was_moved {
                    if let Some(orig) = source_path
                        && dst.is_file()
                    {
                        move_file_safe(&dst, Path::new(orig))?;
                        prune_empty_ancestors(dst.parent(), root);
                    }
                } else if !*in_place && dst.is_file() {
                    fs::remove_file(&dst)?;
                    prune_empty_ancestors(dst.parent(), root);
                }
                store.delete_track_and_prune_empty(*track_id)?;
            }
            UndoOp::ImportCover { rel_path } => {
                let path = root.join(rel_path);
                if path.is_file() {
                    fs::remove_file(&path)?;
                    prune_empty_ancestors(path.parent(), root);
                }
            }
            UndoOp::RemoveEmbeddedCover { rel_path } => {
                let abs = root.join(rel_path);
                if !abs.is_file() {
                    return Err(OpsError::MissingSource(abs));
                }
                remove_front_cover(&abs)?;
            }
            UndoOp::ReopenReview { review_id } => {
                store.update_review_status(*review_id, "pending", now)?;
            }
        }
    }

    store.mark_undo_batch_undone(info.id, now)?;
    let mut updated_info = info;
    updated_info.undone_at = Some(now);

    Ok(UndoResult {
        batch: updated_info,
        reverted_ops: ops.len(),
    })
}

fn cover_err(path: &Path, err: impl std::error::Error) -> TagError {
    TagError {
        path: path.display().to_string(),
        message: err.to_string(),
    }
}

/// Whether `path` carries an embedded front cover.
pub(crate) fn has_front_cover(path: &Path) -> Result<bool, TagError> {
    let tagged = Probe::open(path)
        .map_err(|e| cover_err(path, e))?
        .read()
        .map_err(|e| cover_err(path, e))?;
    Ok(tagged.primary_tag().is_some_and(|tag| {
        tag.pictures()
            .iter()
            .any(|p| p.pic_type() == PictureType::CoverFront)
    }))
}

fn remove_front_cover(path: &Path) -> Result<(), TagError> {
    let mut tagged = Probe::open(path)
        .map_err(|e| cover_err(path, e))?
        .read()
        .map_err(|e| cover_err(path, e))?;
    let Some(tag) = tagged.primary_tag_mut() else {
        return Ok(());
    };
    tag.remove_picture_type(PictureType::CoverFront);
    tagged
        .save_to_path(path, WriteOptions::default())
        .map_err(|e| cover_err(path, e))
}

fn refresh_track_from_disk(
    store: &mut Store,
    root: &Path,
    track_id: i64,
    rel_path: &str,
    now_secs: i64,
) -> Result<(), OpsError> {
    let abs = root.join(rel_path);
    let meta = fs::metadata(&abs)?;
    let size_bytes = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let head_hash = compute_head_hash(&abs, size_bytes)?;
    let raw = read_tags(&abs)?;
    let scanned = into_scanned_track(
        rel_path.to_string(),
        size_bytes,
        mtime_secs,
        head_hash,
        None,
        raw,
    );
    store.refresh_retagged_track(track_id, &scanned, now_secs)?;
    Ok(())
}

fn serialize_undo_ops(ops: &[UndoOp]) -> Result<Vec<(String, String)>, OpsError> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        let json = serde_json::to_string(op)?;
        out.push((op.kind().to_string(), json));
    }
    Ok(out)
}

fn move_file_safe(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device(&err) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn temp_sibling_path(path: &Path, idx: usize) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let pid = std::process::id();
    path.with_file_name(format!(".clio-tmp-{pid}-{idx}-{name}"))
}

fn is_cross_device(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::CrossesDevices || err.raw_os_error() == Some(18)
}

fn rollback_file_moves(completed: &[(PathBuf, PathBuf)], root: &Path) {
    for (src, dst) in completed.iter().rev() {
        if dst.exists() {
            let _ = move_file_safe(dst, src);
            prune_empty_ancestors(dst.parent(), root);
        }
    }
}

fn prune_empty_ancestors(start: Option<&Path>, root: &Path) {
    let mut current = start;
    while let Some(dir) = current {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        match fs::remove_dir(dir) {
            Ok(()) => current = dir.parent(),
            Err(_) => break,
        }
    }
}

fn file_mtime_secs(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathPreset;
    use crate::scan::{ScanOptions, scan_library};
    use crate::tags::FieldEdit;
    use crate::tags::tests::write_minimal_flac;
    use lofty::config::WriteOptions;
    use lofty::prelude::{Accessor, ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use tempfile::TempDir;

    fn make_flac(path: &Path, title: &str, artist: &str, album: &str, year: &str, track: u32) {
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
        tag.insert_text(ItemKey::RecordingDate, year.to_string());
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn attr_organize_retag_and_undo_round_trip() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let incoming = root.join("unsorted/01 Terratus.flac");
        let cover = root.join("unsorted/cover.jpg");
        make_flac(
            &incoming,
            "Terratus",
            "Justin E. Bell",
            "Tyranny",
            "2016",
            1,
        );
        fs::write(&cover, b"coverbytes").unwrap();

        let mut store = Store::open_in_memory().unwrap();
        let mut config = Config::default();
        config.library.root = root.to_path_buf();
        config.library.preset = PathPreset::NasDepth5;
        config.library.asciify_paths = true;

        scan_library(&mut store, root, &ScanOptions::default()).unwrap();

        // 1. Set soundtrack=game on the release via `attr`
        let attr_res = apply_attr(
            &mut store,
            &config,
            &Query::parse("tyranny").unwrap(),
            AttrScope::Releases,
            &[AttrEdit::parse_set("soundtrack=game").unwrap()],
        )
        .unwrap();
        assert_eq!(attr_res.changes.len(), 1);

        // 2. Organize with nas-depth5 preset -> moves track AND cover to Soundtracks/Games/T/Tyranny/
        let org_plan = plan_organize(&store, &config, root, &Query::parse("").unwrap()).unwrap();
        assert!(org_plan.conflicts.is_empty());
        assert_eq!(org_plan.moves.len(), 1);
        assert_eq!(
            org_plan.moves[0].to_rel,
            "Soundtracks/Games/T/Tyranny/01 Terratus.flac"
        );
        assert_eq!(org_plan.cover_moves.len(), 1);

        let org_res = apply_organize(&mut store, &config, root, &org_plan).unwrap();
        assert_eq!(org_res.moved_tracks, 1);
        assert_eq!(org_res.moved_covers, 1);
        assert!(
            root.join("Soundtracks/Games/T/Tyranny/01 Terratus.flac")
                .is_file()
        );
        assert!(root.join("Soundtracks/Games/T/Tyranny/cover.jpg").is_file());
        assert!(!root.join("unsorted").exists()); // empty source dir pruned

        // 3. Retag composer + year -> writes to FLAC and updates SQLite/FTS
        let patch = TagPatch {
            composer: FieldEdit::Set("Justin E. Bell".to_string()),
            year: FieldEdit::Set(2017),
            ..Default::default()
        };
        let retag_plan = plan_retag(
            &store,
            &config,
            root,
            &Query::parse("terratus").unwrap(),
            &patch,
        )
        .unwrap();
        assert_eq!(retag_plan.edits.len(), 1);
        apply_retag(&mut store, &config, root, &retag_plan).unwrap();

        assert_eq!(
            store
                .query_tracks(
                    &Query::parse("composer:\"Justin E. Bell\" year:2017").unwrap(),
                    &ListOptions::default()
                )
                .unwrap()
                .len(),
            1
        );

        // 4. Undo retag -> reverts FLAC tags and SQLite year back to 2016
        apply_undo(&mut store, root, None).unwrap();
        assert_eq!(
            store
                .query_tracks(&Query::parse("year:2016").unwrap(), &ListOptions::default())
                .unwrap()
                .len(),
            1
        );

        // 5. Undo organize -> moves FLAC and cover back to unsorted/ and prunes empty Soundtracks/
        apply_undo(&mut store, root, None).unwrap();
        assert!(incoming.is_file());
        assert!(cover.is_file());
        assert!(!root.join("Soundtracks").exists());

        // 6. Undo attr -> removes soundtrack=game
        apply_undo(&mut store, root, None).unwrap();
        assert!(
            store
                .query_releases(
                    &Query::parse("soundtrack:game").unwrap(),
                    &ListOptions::default()
                )
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn hooks_fire_on_apply_skip_noop_and_warn_without_rolling_back() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("library");
        let incoming = root.join("unsorted/01 Terratus.flac");
        make_flac(
            &incoming,
            "Terratus",
            "Justin E. Bell",
            "Tyranny",
            "2016",
            1,
        );

        let org_log = dir.path().join("post_organize.log");
        let retag_log = dir.path().join("post_retag.log");
        let capture_script = r#"
            out="$1"
            arg_count="$2"
            body="$(cat)"
            printf 'hook=%s\nroot=%s\nbatch=%s\ncount=%s\narg=%s\njson=%s\n' \
                "$CLIO_HOOK" "$CLIO_LIBRARY_ROOT" "$CLIO_BATCH_ID" "$CLIO_CHANGED_COUNT" "$arg_count" "$body" \
                >> "$out"
            echo "noisy stdout must not leak"
        "#;

        let mut store = Store::open_in_memory().unwrap();
        let mut config = Config::default();
        config.library.root = root.clone();
        config.library.preset = PathPreset::NasDepth5;
        config.library.asciify_paths = true;
        config.hooks.insert(
            "post_organize".to_string(),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                capture_script.to_string(),
                "sh".to_string(),
                org_log.display().to_string(),
                "{count}".to_string(),
            ],
        );
        config.hooks.insert(
            "post_retag".to_string(),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                capture_script.to_string(),
                "sh".to_string(),
                retag_log.display().to_string(),
                "{count}".to_string(),
            ],
        );

        scan_library(&mut store, &root, &ScanOptions::default()).unwrap();

        // Planning (dry-run) must never execute hooks.
        let org_plan = plan_organize(&store, &config, &root, &Query::parse("").unwrap()).unwrap();
        assert_eq!(org_plan.moves.len(), 1);
        assert!(!org_log.exists());

        // Applying organize executes post_organize with env vars, expanded args, and JSON stdin.
        let org_res = apply_organize(&mut store, &config, &root, &org_plan).unwrap();
        assert!(org_res.hook_warnings.is_empty());
        let org_out = fs::read_to_string(&org_log).unwrap();
        assert!(org_out.contains("hook=post_organize\n"));
        assert!(org_out.contains(&format!("root={}\n", root.display())));
        assert!(org_out.contains(&format!("batch={}\n", org_res.batch_id.unwrap())));
        assert!(org_out.contains("count=1\n"));
        assert!(org_out.contains("arg=1\n"));
        let json_line = org_out
            .lines()
            .find_map(|l| l.strip_prefix("json="))
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(json_line).unwrap();
        assert_eq!(payload["hook"], "post_organize");
        assert_eq!(payload["changed_count"], 1);
        assert_eq!(payload["batch_id"], org_res.batch_id.unwrap());
        assert_eq!(payload["paths"].as_array().unwrap().len(), 1);

        // No-op organize (0 moves) must NOT fire post_organize again.
        fs::remove_file(&org_log).unwrap();
        let noop_plan = plan_organize(&store, &config, &root, &Query::parse("").unwrap()).unwrap();
        assert!(noop_plan.moves.is_empty());
        let noop_res = apply_organize(&mut store, &config, &root, &noop_plan).unwrap();
        assert!(noop_res.hook_warnings.is_empty());
        assert!(!org_log.exists());

        // Applying retag executes post_retag.
        let patch = TagPatch {
            genre: FieldEdit::Set("Score".to_string()),
            ..Default::default()
        };
        let retag_plan = plan_retag(
            &store,
            &config,
            &root,
            &Query::parse("terratus").unwrap(),
            &patch,
        )
        .unwrap();
        assert!(!retag_log.exists());
        let retag_res = apply_retag(&mut store, &config, &root, &retag_plan).unwrap();
        assert!(retag_res.hook_warnings.is_empty());
        let retag_out = fs::read_to_string(&retag_log).unwrap();
        assert!(retag_out.contains("hook=post_retag\n"));
        assert!(retag_out.contains("count=1\n"));

        // Failing hook returns a clear warning without rolling back the committed retag.
        config.hooks.insert(
            "post_retag".to_string(),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo hook-boom >&2; exit 42".to_string(),
            ],
        );
        let patch2 = TagPatch {
            year: FieldEdit::Set(2017),
            ..Default::default()
        };
        let retag_plan2 = plan_retag(
            &store,
            &config,
            &root,
            &Query::parse("terratus").unwrap(),
            &patch2,
        )
        .unwrap();
        let retag_res2 = apply_retag(&mut store, &config, &root, &retag_plan2).unwrap();
        assert_eq!(retag_res2.updated_tracks, 1);
        assert_eq!(retag_res2.hook_warnings.len(), 1);
        assert_eq!(retag_res2.hook_warnings[0].hook, "post_retag");
        assert!(retag_res2.hook_warnings[0].message.contains("42"));
        assert!(retag_res2.hook_warnings[0].message.contains("hook-boom"));
        // Committed disk & SQLite change must still be intact.
        assert_eq!(
            store
                .query_tracks(&Query::parse("year:2017").unwrap(), &ListOptions::default())
                .unwrap()
                .len(),
            1
        );
    }
}
