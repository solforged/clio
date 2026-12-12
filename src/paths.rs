use crate::config::PathRule;
use crate::model::{AudioFormat, CreditRole, Idiom, ReleaseDetail, TrackDetail, fold_search_text};
use crate::query::{Clause, FieldKey, FieldValue, Predicate, Query, QueryError};
use regex::RegexBuilder;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Error)]
pub enum PathError {
    #[error("invalid path rule query `{query}`: {source}")]
    InvalidRuleQuery {
        query: String,
        #[source]
        source: QueryError,
    },
    #[error("invalid path template `{template}`: {message}")]
    InvalidTemplate { template: String, message: String },
    #[error("no path rule matched track `{0}`")]
    NoMatchingRule(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathOptions {
    pub asciify: bool,
    pub per_disc_numbering: bool,
}

impl Default for PathOptions {
    fn default() -> Self {
        Self {
            asciify: false,
            per_disc_numbering: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub query: Option<Query>,
    pub template: String,
}

pub fn compile_rules(rules: &[PathRule]) -> Result<Vec<CompiledRule>, PathError> {
    let mut compiled = Vec::with_capacity(rules.len());
    for rule in rules {
        let query = match &rule.when {
            Some(raw) => Some(
                Query::parse(raw).map_err(|source| PathError::InvalidRuleQuery {
                    query: raw.clone(),
                    source,
                })?,
            ),
            None => None,
        };
        compiled.push(CompiledRule {
            query,
            template: rule.template.clone(),
        });
    }
    Ok(compiled)
}

/// Computes target relative paths for every track across `releases`, automatically
/// resolving `{unique}` release directory collisions and duplicate track filenames.
pub fn plan_library_paths(
    releases: &[ReleaseDetail],
    rules: &[CompiledRule],
    opts: PathOptions,
) -> Result<HashMap<i64, String>, PathError> {
    // Pass 1: select rule and compute base path for each track with empty `{unique}`.
    let mut chosen_templates: HashMap<i64, &str> = HashMap::new();
    let mut base_paths: HashMap<i64, String> = HashMap::new();
    let mut dir_to_releases: HashMap<String, BTreeSet<i64>> = HashMap::new();

    for release in releases {
        for track in &release.tracks {
            let template = select_template(release, track, rules)?;
            let rendered = render_track_path(template, release, track, "", opts)?;
            if template.contains("{unique}") {
                let dir_key = parent_dir(&rendered).to_ascii_lowercase();
                dir_to_releases
                    .entry(dir_key)
                    .or_default()
                    .insert(release.id);
            }
            chosen_templates.insert(track.id, template);
            base_paths.insert(track.id, rendered);
        }
    }

    // Pass 2: compute minimal distinguishing `{unique}` suffixes for colliding releases.
    let releases_by_id: HashMap<i64, &ReleaseDetail> = releases.iter().map(|r| (r.id, r)).collect();
    let mut release_unique: HashMap<i64, String> = HashMap::new();

    for colliding_ids in dir_to_releases.values() {
        if colliding_ids.len() <= 1 {
            continue;
        }
        let group: Vec<&ReleaseDetail> = colliding_ids
            .iter()
            .filter_map(|id| releases_by_id.get(id).copied())
            .collect();
        assign_unique_suffixes(&group, &mut release_unique);
    }

    let mut final_paths: HashMap<i64, String> = HashMap::with_capacity(base_paths.len());
    let mut used_ci: HashMap<String, usize> = HashMap::new();

    for release in releases {
        let suffix = release_unique
            .get(&release.id)
            .map(String::as_str)
            .unwrap_or("");
        for track in &release.tracks {
            let candidate = if suffix.is_empty() {
                base_paths
                    .remove(&track.id)
                    .expect("track rendered in pass 1")
            } else {
                let template = chosen_templates[&track.id];
                render_track_path(template, release, track, suffix, opts)?
            };

            let resolved = disambiguate_filename(&candidate, &mut used_ci);
            final_paths.insert(track.id, resolved);
        }
    }

    Ok(final_paths)
}

fn select_template<'a>(
    release: &ReleaseDetail,
    track: &TrackDetail,
    rules: &'a [CompiledRule],
) -> Result<&'a str, PathError> {
    for rule in rules {
        let matched = match &rule.query {
            None => true,
            Some(q) => matches_query(release, track, q),
        };
        if matched {
            return Ok(rule.template.as_str());
        }
    }
    Err(PathError::NoMatchingRule(track.rel_path.clone()))
}

fn assign_unique_suffixes(group: &[&ReleaseDetail], out: &mut HashMap<i64, String>) {
    // Try progressively richer distinguishing descriptors until every release in the group is distinct.
    let extractors: [fn(&ReleaseDetail) -> Option<String>; 4] = [
        |r| r.year.map(|y| y.to_string()),
        |r| release_format_label(r),
        |r| r.label.clone(),
        |r| r.catalog_number.clone(),
    ];

    let mut labels: HashMap<i64, Vec<String>> = group.iter().map(|r| (r.id, Vec::new())).collect();

    for extract in extractors {
        let values: HashMap<i64, Option<String>> =
            group.iter().map(|r| (r.id, extract(r))).collect();
        let distinct_non_empty: BTreeSet<&str> = values
            .values()
            .filter_map(|v| v.as_deref())
            .filter(|v| !v.is_empty())
            .collect();
        if distinct_non_empty.len() > 1 {
            for r in group {
                if let Some(Some(val)) = values.get(&r.id)
                    && !val.is_empty()
                {
                    labels.get_mut(&r.id).unwrap().push(val.clone());
                }
            }
            if all_distinct(&labels) {
                break;
            }
        }
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for r in group {
        let base = labels[&r.id].join(", ");
        let key = base.to_ascii_lowercase();
        let seen = counts.entry(key).or_insert(0);
        *seen += 1;
        let suffix = if base.is_empty() {
            if *seen == 1 {
                String::new()
            } else {
                format!(" [{}]", *seen)
            }
        } else if *seen == 1 {
            format!(" [{base}]")
        } else {
            format!(" [{base} {}]", *seen)
        };
        if !suffix.is_empty() {
            out.insert(r.id, suffix);
        }
    }
}

fn all_distinct(labels: &HashMap<i64, Vec<String>>) -> bool {
    let mut seen = BTreeSet::new();
    for parts in labels.values() {
        let key = parts.join(", ").to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            return false;
        }
    }
    true
}

fn release_format_label(release: &ReleaseDetail) -> Option<String> {
    let formats: BTreeSet<String> = release
        .tracks
        .iter()
        .map(|t| t.format.to_ascii_uppercase())
        .collect();
    (!formats.is_empty()).then(|| formats.into_iter().collect::<Vec<_>>().join("+"))
}

fn disambiguate_filename(candidate: &str, used_ci: &mut HashMap<String, usize>) -> String {
    let key = candidate.to_ascii_lowercase();
    let count = used_ci.entry(key).or_insert(0);
    *count += 1;
    if *count == 1 {
        return candidate.to_string();
    }
    let idx = *count;
    let path = Path::new(candidate);
    let ext = path.extension().and_then(|e| e.to_str());
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("_");
    let parent = parent_dir(candidate);
    let filename = match ext {
        Some(e) => format!("{stem} ({idx}).{e}"),
        None => format!("{stem} ({idx})"),
    };
    if parent.is_empty() {
        filename
    } else {
        format!("{parent}/{filename}")
    }
}

pub fn render_track_path(
    template: &str,
    release: &ReleaseDetail,
    track: &TrackDetail,
    unique_suffix: &str,
    opts: PathOptions,
) -> Result<String, PathError> {
    let raw_segments: Vec<&str> = template.split('/').filter(|s| !s.is_empty()).collect();
    if raw_segments.is_empty() {
        return Err(PathError::InvalidTemplate {
            template: template.to_string(),
            message: "template produced no path segments".to_string(),
        });
    }

    let mut segments = Vec::with_capacity(raw_segments.len());
    for raw_seg in raw_segments {
        let expanded = expand_segment(raw_seg, template, release, track, unique_suffix, opts)?;
        let cleaned = clean_dangling_separators(&expanded);
        segments.push(sanitize_segment(&cleaned, opts.asciify));
    }

    if let Some(ext) = Path::new(&track.rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        && let Some(last) = segments.last_mut()
    {
        last.push('.');
        last.push_str(&ext.to_ascii_lowercase());
    }

    Ok(segments.join("/"))
}

fn expand_segment(
    segment: &str,
    full_template: &str,
    release: &ReleaseDetail,
    track: &TrackDetail,
    unique_suffix: &str,
    opts: PathOptions,
) -> Result<String, PathError> {
    let mut out = String::with_capacity(segment.len() + 16);
    let mut rest = segment;

    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            return Err(PathError::InvalidTemplate {
                template: full_template.to_string(),
                message: "unclosed `{` placeholder".to_string(),
            });
        };
        let expr = after_open[..close].trim();
        let value = resolve_placeholder(expr, full_template, release, track, unique_suffix, opts)?;
        out.push_str(&value);
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_placeholder(
    expr: &str,
    full_template: &str,
    release: &ReleaseDetail,
    track: &TrackDetail,
    unique_suffix: &str,
    opts: PathOptions,
) -> Result<String, PathError> {
    if let Some(inner) = expr
        .strip_prefix("alpha_bucket(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let raw = resolve_field(inner.trim(), full_template, release, track, opts)?;
        let folded = if opts.asciify {
            asciify_text(&raw)
        } else {
            raw
        };
        return Ok(alpha_bucket(&folded).to_string());
    }

    if let Some(inner) = expr.strip_prefix("attr(").and_then(|s| s.strip_suffix(')')) {
        let key = inner.trim().to_ascii_lowercase();
        let val = track
            .attrs
            .get(&key)
            .or_else(|| release.attrs.get(&key))
            .cloned()
            .unwrap_or_default();
        return Ok(val);
    }

    if expr == "unique" {
        return Ok(unique_suffix.to_string());
    }

    resolve_field(expr, full_template, release, track, opts)
}

fn resolve_field(
    field: &str,
    full_template: &str,
    release: &ReleaseDetail,
    track: &TrackDetail,
    opts: PathOptions,
) -> Result<String, PathError> {
    let value = match field {
        "artist" => track.artist.clone(),
        "album_artist" | "albumartist" => release.album_artist.clone(),
        "album" | "release" => release.title.clone(),
        "title" => track.title.clone(),
        "year" => track
            .year
            .or(release.year)
            .map(|y| format!("{y:04}"))
            .unwrap_or_default(),
        "original_year" => release
            .original_year
            .or(track.year)
            .or(release.year)
            .map(|y| format!("{y:04}"))
            .unwrap_or_default(),
        "track" => track
            .track_number
            .map(|n| format!("{n:02}"))
            .unwrap_or_else(|| "00".to_string()),
        "disc" => track.disc_number.unwrap_or(1).to_string(),
        "disc_track" => {
            let multi_disc = release.tracks.iter().any(|t| {
                t.disc_total.is_some_and(|d| d > 1) || t.disc_number.is_some_and(|d| d > 1)
            });
            let trk = track
                .track_number
                .map(|n| format!("{n:02}"))
                .unwrap_or_else(|| "00".to_string());
            if opts.per_disc_numbering && multi_disc {
                format!("{}-{trk}", track.disc_number.unwrap_or(1))
            } else {
                trk
            }
        }
        "idiom" => release.idiom.to_string(),
        "format" => track.format.to_ascii_uppercase(),
        "label" => release.label.clone().unwrap_or_default(),
        "genre" => track.genre.clone().unwrap_or_default(),
        "work" => track.work.clone().unwrap_or_default(),
        "composer" => track
            .credits
            .iter()
            .find(|c| matches!(c.role, CreditRole::OriginalComposer | CreditRole::Composer))
            .map(|c| c.name.clone())
            .unwrap_or_default(),
        other => {
            return Err(PathError::InvalidTemplate {
                template: full_template.to_string(),
                message: format!("unknown placeholder `{{{other}}}`"),
            });
        }
    };
    Ok(value)
}

/// Removes awkward leading/trailing separators left behind when an optional field like `{year}` is absent.
fn clean_dangling_separators(segment: &str) -> String {
    let mut s = segment.trim();
    for prefix in ["- ", "— ", "– "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
        }
    }
    for suffix in [" -", " —", " –", " ()", " []"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest.trim_end();
        }
    }
    s.to_string()
}

pub fn parent_dir(rel_path: &str) -> &str {
    match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    }
}

fn matches_query(release: &ReleaseDetail, track: &TrackDetail, query: &Query) -> bool {
    query
        .clauses
        .iter()
        .all(|clause| matches_clause(release, track, clause))
}

fn matches_clause(release: &ReleaseDetail, track: &TrackDetail, clause: &Clause) -> bool {
    let matched = match &clause.predicate {
        Predicate::Text { text } => {
            let needle = fold_search_text(text);
            [
                &track.title,
                &track.artist,
                &release.album_artist,
                &release.title,
            ]
            .iter()
            .any(|hay| fold_search_text(hay).contains(&needle))
        }
        Predicate::Field { key, value } => matches_field(release, track, key, value),
    };
    if clause.negated { !matched } else { matched }
}

fn matches_field(
    release: &ReleaseDetail,
    track: &TrackDetail,
    key: &FieldKey,
    value: &FieldValue,
) -> bool {
    match key {
        FieldKey::Title => match_str_val(&track.title, value),
        FieldKey::Artist => match_str_val(&track.artist, value),
        FieldKey::AlbumArtist => match_str_val(&release.album_artist, value),
        FieldKey::Album => match_str_val(&release.title, value),
        FieldKey::Genre => track
            .genre
            .as_deref()
            .is_some_and(|g| match_str_val(g, value)),
        FieldKey::Label => release
            .label
            .as_deref()
            .is_some_and(|l| match_str_val(l, value)),
        FieldKey::Work => track
            .work
            .as_deref()
            .is_some_and(|w| match_str_val(w, value)),
        FieldKey::Composer => track.credits.iter().any(|c| {
            matches!(c.role, CreditRole::Composer | CreditRole::OriginalComposer)
                && match_str_val(&c.name, value)
        }),
        FieldKey::Idiom => match value {
            FieldValue::Text { value } => value
                .parse::<Idiom>()
                .map(|want| want == release.idiom)
                .unwrap_or_else(|_| release.idiom.as_str().eq_ignore_ascii_case(value)),
            _ => match_str_val(release.idiom.as_str(), value),
        },
        FieldKey::Format => match value {
            FieldValue::Text { value } => match value.to_ascii_lowercase().as_str() {
                "lossless" => track.lossless,
                "lossy" => !track.lossless,
                other => {
                    let canonical: AudioFormat = other.parse().unwrap();
                    track.format.eq_ignore_ascii_case(canonical.as_str())
                }
            },
            _ => match_str_val(&track.format, value),
        },
        FieldKey::Year => match value {
            FieldValue::Year(f) => {
                let Some(y) = track.year.or(release.year) else {
                    return false;
                };
                f.start.is_none_or(|s| y >= s) && f.end.is_none_or(|e| y <= e)
            }
            _ => false,
        },
        FieldKey::Attr(attr_key) => {
            let k = attr_key.to_ascii_lowercase();
            let candidate = track.attrs.get(&k).or_else(|| release.attrs.get(&k));
            candidate.is_some_and(|v| match value {
                FieldValue::Text { value } => fold_search_text(v) == fold_search_text(value),
                _ => match_str_val(v, value),
            })
        }
        _ => false,
    }
}

fn match_str_val(haystack: &str, value: &FieldValue) -> bool {
    match value {
        FieldValue::Text { value } => fold_search_text(haystack).contains(&fold_search_text(value)),
        FieldValue::Regex { pattern } => RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .is_ok_and(|re| re.is_match(haystack)),
        FieldValue::Year(_) => false,
    }
}

/// Returns the alphabetical directory bucket (`A`..=`Z`, or `_` for non-ASCII-alpha).
pub fn alpha_bucket(value: &str) -> char {
    match value.trim().chars().next() {
        Some(ch) if ch.is_ascii_alphabetic() => ch.to_ascii_uppercase(),
        _ => '_',
    }
}

/// Sanitizes a single path component for cross-platform (Linux/macOS/SMB) safety.
pub fn sanitize_segment(raw: &str, asciify: bool) -> String {
    let source = if asciify {
        asciify_text(raw)
    } else {
        raw.to_string()
    };

    let mut out = String::with_capacity(source.len());
    let mut prev_space = false;

    for ch in source.chars() {
        if ch.is_control() {
            continue;
        }
        let mapped = match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if mapped == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }

    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "_".to_string()
    } else {
        trimmed.to_string()
    }
}

fn asciify_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.nfd() {
        if unicode_normalization::char::is_combining_mark(ch) {
            continue;
        }
        if ch.is_ascii() {
            out.push(ch);
            continue;
        }
        match ch {
            'Æ' => out.push_str("AE"),
            'æ' => out.push_str("ae"),
            'Ø' => out.push('O'),
            'ø' => out.push('o'),
            'Ł' => out.push('L'),
            'ł' => out.push('l'),
            'ß' => out.push_str("ss"),
            'Ð' | 'Đ' => out.push('D'),
            'ð' | 'đ' => out.push('d'),
            'Þ' => out.push_str("Th"),
            'þ' => out.push_str("th"),
            '–' | '—' | '−' => out.push('-'),
            '‘' | '’' => out.push('\''),
            '“' | '”' => out.push('"'),
            '…' => out.push_str("..."),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PathPreset, preset_rules};
    use crate::model::{Provenance, ProvenanceSource};
    use std::collections::BTreeMap;

    fn make_release(
        id: i64,
        album_artist: &str,
        title: &str,
        year: Option<i32>,
        idiom: Idiom,
        format: &str,
        attrs: &[(&str, &str)],
    ) -> ReleaseDetail {
        let mut r_attrs = BTreeMap::new();
        for &(k, v) in attrs {
            r_attrs.insert(k.to_string(), v.to_string());
        }
        ReleaseDetail {
            id,
            title: title.to_string(),
            album_artist: album_artist.to_string(),
            year,
            original_year: year,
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
            attrs: r_attrs,
            tracks: vec![TrackDetail {
                id: id * 100 + 1,
                release_id: id,
                rel_path: format!("incoming/{id}.{format}"),
                size_bytes: 1000,
                head_hash: "h".to_string(),
                title: "Opening Theme".to_string(),
                artist: album_artist.to_string(),
                album_artist: album_artist.to_string(),
                album: title.to_string(),
                genre: None,
                disc_number: Some(1),
                disc_total: Some(1),
                track_number: Some(1),
                track_total: Some(10),
                work: None,
                movement: None,
                movement_number: None,
                year,
                length_ms: 120_000,
                format: format.to_string(),
                lossless: format == "flac",
                sample_rate: Some(44100),
                bit_depth: Some(16),
                channels: Some(2),
                bitrate_kbps: None,
                isrc: None,
                mb_recording_id: None,
                mb_track_id: None,
                acoustid_id: None,
                provenance: Provenance {
                    source: ProvenanceSource::Local,
                    confidence: None,
                },
                missing: false,
                credits: vec![],
                attrs: BTreeMap::new(),
            }],
        }
    }

    #[test]
    fn alpha_bucket_matches_nas_convention() {
        assert_eq!(alpha_bucket("Bach"), 'B');
        assert_eq!(alpha_bucket("  tyranny"), 'T');
        assert_eq!(alpha_bucket("2001: A Space Odyssey"), '_');
        assert_eq!(alpha_bucket("...And You Will Know Us"), '_');
        assert_eq!(alpha_bucket(""), '_');
    }

    #[test]
    fn sanitize_segment_handles_separators_and_asciify() {
        assert_eq!(
            sanitize_segment("AC/DC: Back in Black?", false),
            "AC_DC_ Back in Black_"
        );
        assert_eq!(
            sanitize_segment("Víkingur Ólafsson — Bach...", true),
            "Vikingur Olafsson - Bach"
        );
        assert_eq!(sanitize_segment("   ...  ", false), "_");
    }

    #[test]
    fn nas_depth5_preset_routes_games_scores_singles_and_artists() {
        let rules = compile_rules(&preset_rules(PathPreset::NasDepth5)).unwrap();
        let game = make_release(
            1,
            "Justin E. Bell",
            "Tyranny",
            Some(2016),
            Idiom::Score,
            "flac",
            &[("soundtrack", "game")],
        );
        let score = make_release(
            2,
            "Howard Shore",
            "Fellowship of the Ring",
            Some(2001),
            Idiom::Score,
            "flac",
            &[],
        );
        let artist = make_release(
            3,
            "Víkingur Ólafsson",
            "Goldberg Variations",
            Some(2023),
            Idiom::Classical,
            "flac",
            &[],
        );

        let paths = plan_library_paths(
            &[game, score, artist],
            &rules,
            PathOptions {
                asciify: true,
                per_disc_numbering: true,
            },
        )
        .unwrap();

        assert_eq!(
            paths[&101],
            "Soundtracks/Games/T/Tyranny/01 Opening Theme.flac"
        );
        assert_eq!(
            paths[&201],
            "Soundtracks/Scores/F/Fellowship of the Ring/01 Opening Theme.flac"
        );
        assert_eq!(
            paths[&301],
            "Artists/V/Vikingur Olafsson/Goldberg Variations/01 Opening Theme.flac"
        );
    }

    #[test]
    fn unique_disambiguates_colliding_editions_by_year_or_format() {
        let rules = compile_rules(&preset_rules(PathPreset::NasDepth5)).unwrap();
        let gould55 = make_release(
            1,
            "Glenn Gould",
            "Goldberg Variations",
            Some(1955),
            Idiom::Classical,
            "flac",
            &[],
        );
        let gould81 = make_release(
            2,
            "Glenn Gould",
            "Goldberg Variations",
            Some(1981),
            Idiom::Classical,
            "flac",
            &[],
        );
        let tyranny_flac = make_release(
            3,
            "Justin E. Bell",
            "Tyranny",
            Some(2016),
            Idiom::Score,
            "flac",
            &[("soundtrack", "game")],
        );
        let tyranny_mp3 = make_release(
            4,
            "Justin E. Bell",
            "Tyranny",
            Some(2016),
            Idiom::Score,
            "mp3",
            &[("soundtrack", "game")],
        );

        let paths = plan_library_paths(
            &[gould55, gould81, tyranny_flac, tyranny_mp3],
            &rules,
            PathOptions::default(),
        )
        .unwrap();

        assert_eq!(
            paths[&101],
            "Artists/G/Glenn Gould/Goldberg Variations [1955]/01 Opening Theme.flac"
        );
        assert_eq!(
            paths[&201],
            "Artists/G/Glenn Gould/Goldberg Variations [1981]/01 Opening Theme.flac"
        );
        assert_eq!(
            paths[&301],
            "Soundtracks/Games/T/Tyranny [FLAC]/01 Opening Theme.flac"
        );
        assert_eq!(
            paths[&401],
            "Soundtracks/Games/T/Tyranny [MP3]/01 Opening Theme.mp3"
        );
    }

    #[test]
    fn simple_preset_handles_missing_year_without_dangling_dash() {
        let rules = compile_rules(&preset_rules(PathPreset::Simple)).unwrap();
        let undated = make_release(1, "Artist", "Demo Tape", None, Idiom::Album, "flac", &[]);
        let paths = plan_library_paths(&[undated], &rules, PathOptions::default()).unwrap();
        assert_eq!(paths[&101], "Artist/Demo Tape/01 - Opening Theme.flac");
    }
}
