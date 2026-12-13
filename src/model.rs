use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Idiom {
    #[default]
    Album,
    Classical,
    Score,
    Compilation,
    Live,
    Single,
    Spoken,
}

impl Idiom {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::Classical => "classical",
            Self::Score => "score",
            Self::Compilation => "compilation",
            Self::Live => "live",
            Self::Single => "single",
            Self::Spoken => "spoken",
        }
    }
}

impl fmt::Display for Idiom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Idiom {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "album" => Ok(Self::Album),
            "classical" => Ok(Self::Classical),
            "score" | "ost" | "soundtrack" => Ok(Self::Score),
            "compilation" | "comp" => Ok(Self::Compilation),
            "live" | "set" => Ok(Self::Live),
            "single" => Ok(Self::Single),
            "spoken" | "audiobook" | "podcast" => Ok(Self::Spoken),
            _ => Err(format!("unknown idiom: {s}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSource {
    MusicBrainz,
    AcoustId,
    Local,
    User,
}

impl ProvenanceSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MusicBrainz => "musicbrainz",
            Self::AcoustId => "acoustid",
            Self::Local => "local",
            Self::User => "user",
        }
    }
}

impl FromStr for ProvenanceSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "musicbrainz" | "mb" => Ok(Self::MusicBrainz),
            "acoustid" => Ok(Self::AcoustId),
            "local" => Ok(Self::Local),
            "user" => Ok(Self::User),
            _ => Err(format!("unknown provenance source: {s}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub source: ProvenanceSource,
    /// Match confidence in `0.0..=1.0`, if produced by an automated matcher.
    pub confidence: Option<f64>,
}

impl Provenance {
    pub fn is_uncertain(&self, threshold: f64) -> bool {
        self.confidence.is_some_and(|score| score < threshold)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditRole {
    Artist,
    AlbumArtist,
    Composer,
    OriginalComposer,
    Lyricist,
    Arranger,
    Conductor,
    Performer,
    Producer,
    Engineer,
    Mixer,
}

impl CreditRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Artist => "artist",
            Self::AlbumArtist => "album_artist",
            Self::Composer => "composer",
            Self::OriginalComposer => "original_composer",
            Self::Lyricist => "lyricist",
            Self::Arranger => "arranger",
            Self::Conductor => "conductor",
            Self::Performer => "performer",
            Self::Producer => "producer",
            Self::Engineer => "engineer",
            Self::Mixer => "mixer",
        }
    }
}

impl FromStr for CreditRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "artist" => Ok(Self::Artist),
            "album_artist" | "albumartist" => Ok(Self::AlbumArtist),
            "composer" => Ok(Self::Composer),
            "original_composer" => Ok(Self::OriginalComposer),
            "lyricist" => Ok(Self::Lyricist),
            "arranger" => Ok(Self::Arranger),
            "conductor" => Ok(Self::Conductor),
            "performer" => Ok(Self::Performer),
            "producer" => Ok(Self::Producer),
            "engineer" => Ok(Self::Engineer),
            "mixer" => Ok(Self::Mixer),
            _ => Err(format!("unknown credit role: {s}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credit {
    pub name: String,
    pub role: CreditRole,
    pub instrument: Option<String>,
    pub mb_artist_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Flac,
    Alac,
    Wav,
    Aiff,
    WavPack,
    Ape,
    Opus,
    Aac,
    Vorbis,
    Mp3,
    Other(String),
}

impl AudioFormat {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Flac => "flac",
            Self::Alac => "alac",
            Self::Wav => "wav",
            Self::Aiff => "aiff",
            Self::WavPack => "wavpack",
            Self::Ape => "ape",
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Vorbis => "vorbis",
            Self::Mp3 => "mp3",
            Self::Other(name) => name.as_str(),
        }
    }

    pub fn is_lossless(&self) -> bool {
        matches!(
            self,
            Self::Flac | Self::Alac | Self::Wav | Self::Aiff | Self::WavPack | Self::Ape
        )
    }
}

impl fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AudioFormat {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let format = match s.to_ascii_lowercase().as_str() {
            "flac" => Self::Flac,
            "alac" => Self::Alac,
            "wav" => Self::Wav,
            "aiff" | "aif" => Self::Aiff,
            "wavpack" | "wv" => Self::WavPack,
            "ape" => Self::Ape,
            "opus" => Self::Opus,
            "aac" | "m4a" | "mp4" => Self::Aac,
            "vorbis" | "ogg" => Self::Vorbis,
            "mp3" | "mpeg" => Self::Mp3,
            other => Self::Other(other.to_string()),
        };
        Ok(format)
    }
}

/// Summary row for `clio ls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRow {
    pub id: i64,
    pub release_id: i64,
    pub rel_path: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub year: Option<i32>,
    pub length_ms: u64,
    pub format: String,
    pub lossless: bool,
    pub idiom: Idiom,
    pub missing: bool,
}

/// Summary row for `clio ls --albums`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseRow {
    pub id: i64,
    pub title: String,
    pub album_artist: String,
    pub year: Option<i32>,
    pub idiom: Idiom,
    pub track_count: usize,
    pub total_length_ms: u64,
    pub formats: Vec<String>,
    pub label: Option<String>,
    pub missing_tracks: usize,
}

/// Rich view for `clio show`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackDetail {
    pub id: i64,
    pub release_id: i64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub head_hash: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub genre: Option<String>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub work: Option<String>,
    pub movement: Option<String>,
    pub movement_number: Option<u32>,
    pub year: Option<i32>,
    pub length_ms: u64,
    pub format: String,
    pub lossless: bool,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub mb_track_id: Option<String>,
    pub acoustid_id: Option<String>,
    pub provenance: Provenance,
    pub missing: bool,
    pub credits: Vec<Credit>,
    pub attrs: BTreeMap<String, String>,
}

/// Rich release view for `clio show`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseDetail {
    pub id: i64,
    pub title: String,
    pub album_artist: String,
    pub year: Option<i32>,
    pub original_year: Option<i32>,
    pub idiom: Idiom,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub mb_release_id: Option<String>,
    pub mb_release_group_id: Option<String>,
    pub art_path: Option<String>,
    pub provenance: Provenance,
    pub attrs: BTreeMap<String, String>,
    pub tracks: Vec<TrackDetail>,
}

/// Accent-insensitive, lowercased text for FTS5 indexing and name matching.
pub fn fold_search_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.nfd() {
        if unicode_normalization::char::is_combining_mark(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Normalizes a person/ensemble name by stripping trailing numeric citation tags (`[ 23 ]`)
/// and collapsing whitespace.
pub fn clean_name(name: &str) -> String {
    let mut name = name.trim();
    if let Some(open) = name.rfind('[') {
        let suffix = &name[open..];
        if suffix.ends_with(']')
            && suffix[1..suffix.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_whitespace())
        {
            name = name[..open].trim_end();
        }
    }
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" ,", ",")
}

pub fn name_key(name: &str) -> String {
    fold_search_text(&clean_name(name))
}

const EXPLICIT_CREDIT_SEPARATORS: [&str; 4] = [";", " feat. ", " ft. ", " featuring "];
const AMBIGUOUS_CREDIT_SEPARATORS: [&str; 4] = [" & ", " and ", ",", "/"];

/// Parses a leading 4-digit year (`YYYY`, > 0) from an ISO date or tag string.
pub fn parse_year_prefix(raw: &str) -> Option<i32> {
    let prefix = raw.trim().get(..4)?;
    if !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<i32>().ok().filter(|&y| y > 0)
}

/// Normalizes an ISO-8601 release date into `YYYY-MM-DD`, `YYYY-MM`, or `YYYY`.
///
/// Accepts full timestamps (e.g. `2016-11-10T00:00:00Z`) by stripping the time suffix,
/// and trims MusicBrainz/tagger unknown-component tails (`-??`, `-00`).
pub fn normalize_iso_date(raw: &str) -> Option<String> {
    let s = raw.trim();
    let year = parse_year_prefix(s)?;
    let rest = &s[4..];
    if rest.is_empty() || matches!(rest, "-00" | "-??" | "-00-00" | "-??-??") {
        return Some(format!("{year:04}"));
    }
    let after_year = rest.strip_prefix('-')?;
    let month_str = after_year.get(..2)?;
    if !month_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month: u32 = month_str.parse().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let after_month = &after_year[2..];
    if after_month.is_empty() || matches!(after_month, "-00" | "-??") {
        return Some(format!("{year:04}-{month:02}"));
    }
    let after_dash = after_month.strip_prefix('-')?;
    let day_str = after_dash.get(..2)?;
    if !day_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = day_str.parse().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let tail = &after_dash[2..];
    if tail.is_empty() || tail.starts_with(['T', 't', ' ']) {
        return Some(format!("{year:04}-{month:02}-{day:02}"));
    }
    None
}

/// Conservative credit splitting matching Meret's conventions:
/// `;`, `feat.`, `ft.`, `featuring` always split; `&`, `and`, `,`, `/` split only when
/// every part has at least two words (preserving "Simon & Garfunkel", "AC/DC", "Gibbons, Orlando").
pub fn split_credit(written: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, _) in written.char_indices() {
        if i < start {
            continue;
        }
        if let Some(sep) = EXPLICIT_CREDIT_SEPARATORS
            .iter()
            .find(|s| ascii_starts_with(&written[i..], s))
        {
            split_ambiguous(&written[start..i], &mut out);
            start = i + sep.len();
        }
    }
    split_ambiguous(&written[start..], &mut out);
    out.retain(|s| !s.is_empty());
    let mut seen = HashSet::new();
    out.retain(|s| seen.insert(name_key(s)));
    out
}

/// Whether a single canonical artist name contains credit separators or would not round-trip
/// verbatim through `split_credit`, so tag writers should emit an explicit 1-element
/// `ARTISTS` / `ALBUMARTISTS` tag to keep scanning unambiguous.
pub fn needs_explicit_artist_tag(written: &str, canonical: &str) -> bool {
    let clean_canonical = clean_name(canonical);
    if clean_canonical.is_empty() {
        return false;
    }
    let split = split_credit(written);
    if split.len() != 1 || name_key(&split[0]) != name_key(&clean_canonical) {
        return true;
    }
    [written, canonical].iter().any(|text| {
        EXPLICIT_CREDIT_SEPARATORS
            .iter()
            .chain(&AMBIGUOUS_CREDIT_SEPARATORS)
            .any(|sep| contains_ascii_case_insensitive(text, sep))
    })
}

/// Explicit multi-value tags (`ARTISTS`, `ALBUMARTISTS`, or repeated frames) outrank heuristic splitting.
pub fn extract_people(written: Option<&str>, explicit_values: &[String]) -> Vec<String> {
    if explicit_values.is_empty() {
        return written.map(split_credit).unwrap_or_default();
    }
    let mut seen = HashSet::new();
    explicit_values
        .iter()
        .map(|s| clean_name(s))
        .filter(|s| !s.is_empty() && seen.insert(name_key(s)))
        .collect()
}

/// Parses role tag values, keeping parenthesized instruments (`"Joji Hirota (shakuhachi)"`)
/// and skipping placeholder notes (`"unknown"`, `"composer unknown"`, sentences > 6 words).
pub fn extract_role_people(values: &[String]) -> Vec<(String, Option<String>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in values.iter().flat_map(|v| v.split(';')) {
        let (names, detail) = match part
            .trim()
            .strip_suffix(')')
            .and_then(|v| v.rsplit_once(" ("))
        {
            Some((names, detail)) if !detail.trim().is_empty() => {
                (names, Some(detail.trim().to_owned()))
            }
            _ => (part, None),
        };
        for name in split_credit(names) {
            if is_valid_credit_name(&name) && seen.insert(name_key(&name)) {
                out.push((name, detail.clone()));
            }
        }
    }
    out
}

fn is_valid_credit_name(name: &str) -> bool {
    const NO_ONE: [&str; 6] = [
        "unknown",
        "composer unknown",
        "anonymous",
        "various",
        "n/a",
        "none",
    ];
    name.split_whitespace().count() <= 6 && !NO_ONE.contains(&name.to_lowercase().as_str())
}

fn ascii_starts_with(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

fn split_ambiguous(text: &str, out: &mut Vec<String>) {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut commas = 0usize;
    for (i, _) in text.char_indices() {
        if i < start {
            continue;
        }
        if let Some(sep) = AMBIGUOUS_CREDIT_SEPARATORS
            .iter()
            .find(|s| ascii_starts_with(&text[i..], s))
        {
            parts.push(text[start..i].trim());
            commas += usize::from(*sep == ",");
            start = i + sep.len();
        }
    }
    parts.push(text[start..].trim());
    let surname_first = commas == 1 && parts.len() == 2 && looks_like_given_names(parts[1]);
    if parts.len() > 1 && !surname_first && parts.iter().all(|s| s.split_whitespace().count() >= 2)
    {
        out.extend(parts.into_iter().map(clean_name));
    } else {
        out.push(clean_name(text));
    }
}

fn looks_like_given_names(text: &str) -> bool {
    text.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        matches!(
            word.as_str(),
            "orlando"
                | "mikhail"
                | "nikolai"
                | "johann"
                | "johannes"
                | "sebastian"
                | "james"
                | "john"
                | "george"
                | "thomas"
                | "william"
                | "henry"
                | "ralph"
                | "edward"
                | "richard"
                | "robert"
                | "paul"
                | "peter"
                | "michael"
                | "alan"
                | "david"
                | "anton"
                | "ludwig"
                | "wolfgang"
                | "amadeus"
                | "franz"
                | "joseph"
                | "carl"
                | "charles"
        ) || word.ends_with("ovich")
            || word.ends_with("evich")
            || word.ends_with("ovna")
            || word.ends_with("evna")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idiom_parses_aliases() {
        assert_eq!("ost".parse::<Idiom>().unwrap(), Idiom::Score);
        assert_eq!("Classical".parse::<Idiom>().unwrap(), Idiom::Classical);
        assert!("unknown".parse::<Idiom>().is_err());
    }

    #[test]
    fn provenance_flags_uncertain_below_threshold() {
        let low = Provenance {
            source: ProvenanceSource::MusicBrainz,
            confidence: Some(0.84),
        };
        let high = Provenance {
            source: ProvenanceSource::MusicBrainz,
            confidence: Some(0.96),
        };
        let local = Provenance {
            source: ProvenanceSource::Local,
            confidence: None,
        };
        assert!(low.is_uncertain(0.92));
        assert!(!high.is_uncertain(0.92));
        assert!(!local.is_uncertain(0.92));
    }

    #[test]
    fn audio_format_lossless_classification() {
        assert!(AudioFormat::Flac.is_lossless());
        assert!(AudioFormat::Alac.is_lossless());
        assert!(!AudioFormat::Opus.is_lossless());
        assert!(!AudioFormat::Mp3.is_lossless());
    }

    #[test]
    fn fold_search_text_removes_diacritics_and_normalizes_space() {
        assert_eq!(
            fold_search_text("  Víkingur   Ólafsson "),
            "vikingur olafsson"
        );
    }

    #[test]
    fn credit_splitting_preserves_bands_and_surname_first() {
        assert_eq!(split_credit("Simon & Garfunkel"), ["Simon & Garfunkel"]);
        assert_eq!(split_credit("AC/DC"), ["AC/DC"]);
        assert_eq!(split_credit("Gibbons, Orlando"), ["Gibbons, Orlando"]);
        assert_eq!(
            split_credit("Roger Briggs & Mark Cromer"),
            ["Roger Briggs", "Mark Cromer"]
        );
        assert_eq!(split_credit("Simon Park [ 23 ]"), ["Simon Park"]);
    }

    #[test]
    fn role_people_extracts_instruments_and_drops_placeholders() {
        let raw = vec![
            "Joji Hirota (shakuhachi); composer unknown".to_string(),
            "not separately itemized in the release notes".to_string(),
        ];
        assert_eq!(
            extract_role_people(&raw),
            vec![("Joji Hirota".to_string(), Some("shakuhachi".to_string()))]
        );
    }

    #[test]
    fn normalizes_iso_dates_across_precision_levels() {
        assert_eq!(
            normalize_iso_date("2016-11-10").as_deref(),
            Some("2016-11-10")
        );
        assert_eq!(normalize_iso_date("2016-11").as_deref(), Some("2016-11"));
        assert_eq!(normalize_iso_date("2016").as_deref(), Some("2016"));
        assert_eq!(
            normalize_iso_date("2016-11-10T08:00:00Z").as_deref(),
            Some("2016-11-10")
        );
        assert_eq!(normalize_iso_date("2016-??-??").as_deref(), Some("2016"));
        assert_eq!(normalize_iso_date("2016-11-00").as_deref(), Some("2016-11"));
        assert_eq!(normalize_iso_date("2016-13-01"), None);
        assert_eq!(normalize_iso_date("0000"), None);
        assert_eq!(normalize_iso_date("+201"), None);
    }

    #[test]
    fn detects_ambiguous_single_artist_names_needing_explicit_tag() {
        assert!(!needs_explicit_artist_tag(
            "Justin E. Bell",
            "Justin E. Bell"
        ));
        assert!(!needs_explicit_artist_tag("Glenn Gould", "Glenn Gould"));
        assert!(needs_explicit_artist_tag(
            "Simon & Garfunkel",
            "Simon & Garfunkel"
        ));
        assert!(needs_explicit_artist_tag(
            "Earth, Wind & Fire",
            "Earth, Wind & Fire"
        ));
        assert!(needs_explicit_artist_tag(
            "Crosby, Stills & Nash",
            "Crosby, Stills & Nash"
        ));
        assert!(needs_explicit_artist_tag(
            "Nick Cave & The Bad Seeds",
            "Nick Cave & The Bad Seeds"
        ));
        assert!(needs_explicit_artist_tag("AC/DC", "AC/DC"));
    }
}
