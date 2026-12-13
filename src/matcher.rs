use crate::model::fold_search_text;
use crate::provider::CatalogRelease;
use crate::provider::fingerprint::AudioFingerprint;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

const AMBIGUITY_MARGIN: f64 = 0.04;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncomingFileSummary {
    pub abs_path: PathBuf,
    pub file_name: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub year: Option<i32>,
    pub length_ms: u64,
    pub mb_release_id: Option<String>,
    pub mb_recording_id: Option<String>,
    pub acoustid_id: Option<String>,
    pub fingerprint: Option<AudioFingerprint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncomingGroup {
    pub source_dir: PathBuf,
    pub files: Vec<IncomingFileSummary>,
    pub local_cover: Option<PathBuf>,
}

impl IncomingGroup {
    pub fn majority_album(&self) -> Option<String> {
        most_common(self.files.iter().filter_map(|f| f.album.as_deref()))
    }

    pub fn majority_album_artist(&self) -> Option<String> {
        most_common(
            self.files
                .iter()
                .filter_map(|f| f.album_artist.as_deref().or(f.artist.as_deref())),
        )
    }

    pub fn majority_mb_release_id(&self) -> Option<String> {
        most_common(self.files.iter().filter_map(|f| f.mb_release_id.as_deref()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackMapping {
    pub incoming_index: usize,
    pub catalog_index: usize,
    pub title_similarity: f64,
    pub duration_delta_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchCandidate {
    pub release: CatalogRelease,
    pub score: f64,
    pub mappings: Vec<TrackMapping>,
    pub unmatched_incoming: usize,
    pub missing_catalog: usize,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MatchDecision {
    AutoApply {
        candidate_index: usize,
    },
    NeedsReview {
        reason: String,
        best_score: Option<f64>,
    },
}

pub fn score_candidate(group: &IncomingGroup, release: CatalogRelease) -> MatchCandidate {
    let mut reasons = Vec::new();
    let incoming_album = group.majority_album().unwrap_or_default();
    let incoming_artist = group.majority_album_artist().unwrap_or_default();

    let album_sim = if incoming_album.is_empty() {
        0.5
    } else {
        text_similarity(&incoming_album, &release.title)
    };
    let artist_sim = if incoming_artist.is_empty() {
        0.5
    } else {
        text_similarity(&incoming_artist, &release.album_artist)
    };

    // Build all candidate (incoming, catalog) pair scores and assign greedily best-first.
    let mut pair_scores: Vec<(f64, usize, usize, f64, Option<u64>)> = Vec::new();
    for (inc_idx, inc) in group.files.iter().enumerate() {
        let inc_title = inc.title.as_deref().unwrap_or(inc.file_name.as_str());
        for (cat_idx, cat) in release.tracks.iter().enumerate() {
            if let (Some(a), Some(b)) = (&inc.mb_recording_id, &cat.mb_recording_id)
                && a == b
            {
                let delta = cat.length_ms.map(|l| inc.length_ms.abs_diff(l));
                pair_scores.push((1.0, inc_idx, cat_idx, 1.0, delta));
                continue;
            }
            let title_sim = text_similarity(inc_title, &cat.title);
            let (dur_sim, delta) = match cat.length_ms {
                Some(cat_ms) if inc.length_ms > 0 && cat_ms > 0 => {
                    let diff = inc.length_ms.abs_diff(cat_ms);
                    let sim = duration_similarity(diff);
                    (sim, Some(diff))
                }
                _ => (0.85, None),
            };
            let pos_bonus = if inc.track_number == Some(cat.track_number)
                && inc.disc_number.unwrap_or(1) == cat.disc_number
            {
                1.0
            } else {
                0.0
            };
            let combined = title_sim * 0.65 + dur_sim * 0.25 + pos_bonus * 0.10;
            pair_scores.push((combined, inc_idx, cat_idx, title_sim, delta));
        }
    }
    pair_scores.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut used_inc = HashSet::new();
    let mut used_cat = HashSet::new();
    let mut mappings = Vec::new();
    let mut track_score_sum = 0.0;

    for (combined, inc_idx, cat_idx, title_sim, delta) in pair_scores {
        if used_inc.contains(&inc_idx) || used_cat.contains(&cat_idx) {
            continue;
        }
        // Reject wildly unrelated pairings when neither title nor duration matches.
        if combined < 0.25 {
            continue;
        }
        used_inc.insert(inc_idx);
        used_cat.insert(cat_idx);
        track_score_sum += combined;
        mappings.push(TrackMapping {
            incoming_index: inc_idx,
            catalog_index: cat_idx,
            title_similarity: title_sim,
            duration_delta_ms: delta,
        });
    }
    mappings.sort_by_key(|m| m.incoming_index);

    let inc_len = group.files.len();
    let cat_len = release.tracks.len();
    let unmatched_incoming = inc_len.saturating_sub(mappings.len());
    let missing_catalog = cat_len.saturating_sub(mappings.len());

    let avg_track = if inc_len == 0 {
        0.0
    } else {
        track_score_sum / (inc_len as f64)
    };
    let count_ratio = if inc_len == 0 || cat_len == 0 {
        0.0
    } else {
        (inc_len.min(cat_len) as f64) / (inc_len.max(cat_len) as f64)
    };

    let mut score = avg_track * 0.50 + album_sim * 0.25 + artist_sim * 0.20 + count_ratio * 0.05;

    if group.majority_mb_release_id().as_deref() == Some(release.mb_release_id.as_str()) {
        score = (score + 0.06).min(1.0);
        reasons.push("embedded MB release ID match".to_string());
    }
    if album_sim >= 0.95 {
        reasons.push("album title exact".to_string());
    }
    if artist_sim >= 0.95 {
        reasons.push("album artist exact".to_string());
    }
    reasons.push(format!(
        "{}/{} incoming tracks paired ({} catalog tracks)",
        mappings.len(),
        inc_len,
        cat_len
    ));

    MatchCandidate {
        release,
        score: score.clamp(0.0, 1.0),
        mappings,
        unmatched_incoming,
        missing_catalog,
        reasons,
    }
}

pub fn decide_match(candidates: &[MatchCandidate], threshold: f64) -> MatchDecision {
    let Some(best) = candidates.first() else {
        return MatchDecision::NeedsReview {
            reason: "unmatched".to_string(),
            best_score: None,
        };
    };

    if best.unmatched_incoming > 0 {
        return MatchDecision::NeedsReview {
            reason: "incomplete_track_mapping".to_string(),
            best_score: Some(best.score),
        };
    }

    if best.score < threshold {
        return MatchDecision::NeedsReview {
            reason: "low_confidence".to_string(),
            best_score: Some(best.score),
        };
    }

    if let Some(second) = candidates.get(1)
        && second.release.mb_release_id != best.release.mb_release_id
        && (best.score - second.score) < AMBIGUITY_MARGIN
    {
        return MatchDecision::NeedsReview {
            reason: "ambiguous".to_string(),
            best_score: Some(best.score),
        };
    }

    MatchDecision::AutoApply { candidate_index: 0 }
}

pub fn text_similarity(a: &str, b: &str) -> f64 {
    let fa = fold_search_text(a);
    let fb = fold_search_text(b);
    if fa.is_empty() && fb.is_empty() {
        return 1.0;
    }
    if fa == fb {
        return 1.0;
    }
    if fa.is_empty() || fb.is_empty() {
        return 0.0;
    }
    let lev = normalized_levenshtein(&fa, &fb);
    let jac = token_jaccard(&fa, &fb);
    (lev * 0.7 + jac * 0.3).clamp(0.0, 1.0)
}

fn duration_similarity(diff_ms: u64) -> f64 {
    if diff_ms <= 3_000 {
        1.0
    } else if diff_ms <= 15_000 {
        1.0 - ((diff_ms - 3_000) as f64 / 12_000.0) * 0.4
    } else if diff_ms <= 45_000 {
        0.6 - ((diff_ms - 15_000) as f64 / 30_000.0) * 0.6
    } else {
        0.0
    }
}

fn normalized_levenshtein(a: &str, b: &str) -> f64 {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let max_len = a_chars.len().max(b_chars.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ca) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[b_chars.len()];
    1.0 - (dist as f64 / max_len as f64)
}

fn token_jaccard(a: &str, b: &str) -> f64 {
    let ta: HashSet<&str> = a
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let tb: HashSet<&str> = b
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count();
    let union = ta.union(&tb).count();
    inter as f64 / union as f64
}

fn most_common<'a>(iter: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for item in iter {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            *counts.entry(trimmed).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(s, _)| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Idiom, ProvenanceSource};
    use crate::provider::CatalogTrack;

    fn sample_group() -> IncomingGroup {
        IncomingGroup {
            source_dir: PathBuf::from("/tmp/tyranny"),
            local_cover: None,
            files: vec![
                IncomingFileSummary {
                    abs_path: PathBuf::from("/tmp/tyranny/01.flac"),
                    file_name: "01.flac".to_string(),
                    title: Some("Terratus".to_string()),
                    artist: Some("Justin E. Bell".to_string()),
                    album: Some("Tyranny Official Soundtrack".to_string()),
                    album_artist: Some("Justin E. Bell".to_string()),
                    disc_number: Some(1),
                    track_number: Some(1),
                    year: Some(2016),
                    length_ms: 185_000,
                    mb_release_id: None,
                    mb_recording_id: None,
                    acoustid_id: None,
                    fingerprint: None,
                },
                IncomingFileSummary {
                    abs_path: PathBuf::from("/tmp/tyranny/02.flac"),
                    file_name: "02.flac".to_string(),
                    title: Some("Kyros".to_string()),
                    artist: Some("Justin E. Bell".to_string()),
                    album: Some("Tyranny Official Soundtrack".to_string()),
                    album_artist: Some("Justin E. Bell".to_string()),
                    disc_number: Some(1),
                    track_number: Some(2),
                    year: Some(2016),
                    length_ms: 140_000,
                    mb_release_id: None,
                    mb_recording_id: None,
                    acoustid_id: None,
                    fingerprint: None,
                },
            ],
        }
    }

    fn sample_release(id: &str, title: &str) -> CatalogRelease {
        CatalogRelease {
            mb_release_id: id.to_string(),
            mb_release_group_id: Some("rg-1".to_string()),
            title: title.to_string(),
            album_artist: "Justin E. Bell".to_string(),
            album_artists: vec!["Justin E. Bell".to_string()],
            mb_album_artist_ids: vec!["a1".to_string()],
            year: Some(2016),
            release_date: Some("2016-11-10".to_string()),
            original_year: Some(2016),
            original_release_date: Some("2016-11-10".to_string()),
            label: Some("Obsidian".to_string()),
            catalog_number: None,
            country: Some("XW".to_string()),
            idiom_hint: Some(Idiom::Score),
            source: ProvenanceSource::MusicBrainz,
            tracks: vec![
                CatalogTrack {
                    disc_number: 1,
                    disc_total: 1,
                    track_number: 1,
                    track_total: 2,
                    title: "Terratus".to_string(),
                    artist: "Justin E. Bell".to_string(),
                    artists: vec!["Justin E. Bell".to_string()],
                    mb_artist_ids: vec!["a1".to_string()],
                    length_ms: Some(185_500),
                    mb_recording_id: Some("rec1".to_string()),
                    mb_track_id: Some("t1".to_string()),
                    work: None,
                    mb_work_id: None,
                    work_composer: None,
                    isrc: None,
                    credits: vec![],
                },
                CatalogTrack {
                    disc_number: 1,
                    disc_total: 1,
                    track_number: 2,
                    track_total: 2,
                    title: "Kyros".to_string(),
                    artist: "Justin E. Bell".to_string(),
                    artists: vec!["Justin E. Bell".to_string()],
                    mb_artist_ids: vec!["a1".to_string()],
                    length_ms: Some(140_200),
                    mb_recording_id: Some("rec2".to_string()),
                    mb_track_id: Some("t2".to_string()),
                    work: None,
                    mb_work_id: None,
                    work_composer: None,
                    isrc: None,
                    credits: vec![],
                },
            ],
        }
    }

    #[test]
    fn exact_match_auto_applies_and_close_runner_up_flags_ambiguous() {
        let group = sample_group();
        let exact = score_candidate(
            &group,
            sample_release("rel-1", "Tyranny Official Soundtrack"),
        );
        assert!(exact.score > 0.95);
        assert_eq!(
            decide_match(std::slice::from_ref(&exact), 0.92),
            MatchDecision::AutoApply { candidate_index: 0 }
        );

        let tie = score_candidate(
            &group,
            sample_release("rel-2", "Tyranny Official Soundtrack"),
        );
        assert_eq!(
            decide_match(&[exact, tie], 0.92),
            MatchDecision::NeedsReview {
                reason: "ambiguous".to_string(),
                best_score: Some(1.0),
            }
        );
    }

    #[test]
    fn poor_match_queues_for_review() {
        let group = sample_group();
        let bad = score_candidate(
            &group,
            sample_release("rel-x", "Completely Different Album"),
        );
        assert!(bad.score < 0.92);
        assert!(matches!(
            decide_match(&[bad], 0.92),
            MatchDecision::NeedsReview { reason, .. } if reason == "low_confidence"
        ));
    }
}
