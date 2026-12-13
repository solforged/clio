use crate::model::{
    AudioFormat, Credit, CreditRole, Idiom, extract_people, extract_role_people, fold_search_text,
};
use crate::provider::{CatalogRelease, CatalogTrack, CoverArt};
use crate::store::ScannedTrack;
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{Accessor, ItemKey};
use lofty::probe::Probe;
use lofty::tag::{ItemValue, Tag, TagItem};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use thiserror::Error;

const HEAD_TAIL_BYTES: usize = 64 * 1024;

const ROLE_KEYS: [(ItemKey, CreditRole); 8] = [
    (ItemKey::Composer, CreditRole::Composer),
    (ItemKey::Lyricist, CreditRole::Lyricist),
    (ItemKey::Arranger, CreditRole::Arranger),
    (ItemKey::Conductor, CreditRole::Conductor),
    (ItemKey::Performer, CreditRole::Performer),
    (ItemKey::Producer, CreditRole::Producer),
    (ItemKey::Engineer, CreditRole::Engineer),
    (ItemKey::MixEngineer, CreditRole::Mixer),
];

#[derive(Debug, Error)]
#[error("{path}: {message}")]
pub struct TagError {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct RawTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub album_artists: Vec<String>,
    pub genre: Option<String>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub year: Option<i32>,
    pub original_year: Option<i32>,
    pub work: Option<String>,
    pub movement: Option<String>,
    pub movement_number: Option<u32>,
    pub original_composer: Option<String>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub mb_track_id: Option<String>,
    pub mb_release_id: Option<String>,
    pub mb_release_group_id: Option<String>,
    pub mb_work_id: Option<String>,
    pub mb_artist_ids: Vec<String>,
    pub mb_album_artist_ids: Vec<String>,
    pub acoustid_id: Option<String>,
    pub role_tags: Vec<(CreditRole, Vec<String>)>,
    pub length_ms: u64,
    pub format: Option<AudioFormat>,
    pub lossless: bool,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
}

pub fn is_audio_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "flac"
            | "mp3"
            | "m4a"
            | "mp4"
            | "m4b"
            | "alac"
            | "aac"
            | "ogg"
            | "oga"
            | "opus"
            | "wav"
            | "aif"
            | "aiff"
            | "wv"
            | "ape"
            | "spx"
    )
}

/// Returns a lower-is-better priority if `path` is a folder cover art image.
pub fn cover_priority(path: &Path) -> Option<u8> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        return None;
    }
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let prio = match stem.as_str() {
        "cover" => 0,
        "front" => 1,
        "folder" => 2,
        "album" => 3,
        "albumart" | "art" => 4,
        _ => 10,
    };
    Some(prio)
}

pub fn read_tags(path: &Path) -> Result<RawTags, TagError> {
    let options = ParseOptions::new().read_cover_art(false);
    let tagged = Probe::open(path)
        .map_err(|e| tag_err(path, e))?
        .options(options)
        .read()
        .map_err(|e| tag_err(path, e))?;

    let file_type = tagged.file_type();
    let props = tagged.properties();
    let lossless = match file_type {
        FileType::WavPack => wavpack_lossless(path),
        FileType::Flac | FileType::Wav | FileType::Aiff | FileType::Ape => true,
        _ => props.bit_depth().is_some(),
    };
    let format = match file_type {
        FileType::Flac => AudioFormat::Flac,
        FileType::Mp4 if lossless => AudioFormat::Alac,
        FileType::Mp4 | FileType::Aac => AudioFormat::Aac,
        FileType::Mpeg => AudioFormat::Mp3,
        FileType::Vorbis => AudioFormat::Vorbis,
        FileType::Opus => AudioFormat::Opus,
        FileType::Wav => AudioFormat::Wav,
        FileType::Aiff => AudioFormat::Aiff,
        FileType::Ape => AudioFormat::Ape,
        FileType::WavPack => AudioFormat::WavPack,
        other => AudioFormat::Other(format!("{other:?}").to_ascii_lowercase()),
    };

    let mut out = RawTags {
        length_ms: props.duration().as_millis() as u64,
        format: Some(format),
        lossless,
        sample_rate: props.sample_rate(),
        bit_depth: props.bit_depth(),
        channels: props.channels(),
        bitrate_kbps: props.audio_bitrate(),
        ..Default::default()
    };

    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return Ok(out);
    };

    let single = |key: ItemKey| {
        tag.get_string(key)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let multi = |key: ItemKey| {
        tag.get_strings(key)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    out.title = tag
        .title()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    out.artist = credit_tags(
        tag,
        ItemKey::TrackArtist,
        ItemKey::TrackArtists,
        &mut out.artists,
    );
    out.album = tag
        .album()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    out.album_artist = credit_tags(
        tag,
        ItemKey::AlbumArtist,
        ItemKey::AlbumArtists,
        &mut out.album_artists,
    );
    out.genre = tag
        .genre()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    out.track_number = tag.track();
    out.track_total = tag.track_total();
    out.disc_number = tag.disk();
    out.disc_total = tag.disk_total();
    out.year = tag
        .date()
        .map(|d| i32::from(d.year))
        .filter(|&y| y > 0)
        .or_else(|| single(ItemKey::RecordingDate).and_then(|s| parse_year_prefix(&s)))
        .or_else(|| single(ItemKey::Year).and_then(|s| parse_year_prefix(&s)))
        .or_else(|| single(ItemKey::ReleaseDate).and_then(|s| parse_year_prefix(&s)));
    out.original_year = single(ItemKey::OriginalReleaseDate).and_then(|s| parse_year_prefix(&s));

    out.work = single(ItemKey::Work);
    out.movement = single(ItemKey::Movement);
    out.movement_number = single(ItemKey::MovementNumber)
        .and_then(|n| n.split('/').next()?.trim().parse::<u32>().ok());
    out.label = single(ItemKey::Label);
    out.catalog_number = single(ItemKey::CatalogNumber);
    out.isrc = single(ItemKey::Isrc);

    out.mb_recording_id = single(ItemKey::MusicBrainzRecordingId);
    out.mb_track_id = single(ItemKey::MusicBrainzTrackId);
    out.mb_release_id = single(ItemKey::MusicBrainzReleaseId);
    out.mb_release_group_id = single(ItemKey::MusicBrainzReleaseGroupId);
    out.mb_work_id = single(ItemKey::MusicBrainzWorkId);
    out.mb_artist_ids = split_mbids(multi(ItemKey::MusicBrainzArtistId));
    out.mb_album_artist_ids = split_mbids(multi(ItemKey::MusicBrainzReleaseArtistId));
    out.acoustid_id = single(ItemKey::AcoustId);

    for (key, role) in ROLE_KEYS {
        let values = multi(key);
        if values.is_empty() {
            continue;
        }
        match out.role_tags.iter_mut().find(|(r, _)| *r == role) {
            Some((_, existing)) => existing.extend(values),
            None => out.role_tags.push((role, values)),
        }
    }

    if matches!(
        file_type,
        FileType::Flac | FileType::Vorbis | FileType::Opus | FileType::Speex
    ) {
        out.original_composer = vorbis_comment(path, file_type, "ORIGINAL_COMPOSER");
    }

    Ok(out)
}

/// Fast BLAKE3 hash over file size plus up to 64 KiB from head and tail.
pub fn compute_head_hash(path: &Path, size_bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&size_bytes.to_le_bytes());

    let mut buf = vec![0u8; HEAD_TAIL_BYTES];
    let n = read_up_to(&mut file, &mut buf)?;
    hasher.update(&buf[..n]);

    if size_bytes > HEAD_TAIL_BYTES as u64 {
        let tail_start = size_bytes - (HEAD_TAIL_BYTES as u64).min(size_bytes);
        file.seek(SeekFrom::Start(tail_start))?;
        let m = read_up_to(&mut file, &mut buf)?;
        hasher.update(&buf[..m]);
    }

    Ok(hasher.finalize().to_hex().to_string())
}

pub fn build_credits(tags: &RawTags) -> Vec<Credit> {
    let mut credits = Vec::new();

    let artists = extract_people(tags.artist.as_deref(), &tags.artists);
    for (idx, name) in artists.iter().enumerate() {
        let mb_artist_id =
            (tags.mb_artist_ids.len() == artists.len()).then(|| tags.mb_artist_ids[idx].clone());
        credits.push(Credit {
            name: name.clone(),
            role: CreditRole::Artist,
            instrument: None,
            mb_artist_id,
        });
    }

    let album_artists = extract_people(tags.album_artist.as_deref(), &tags.album_artists);
    for (idx, name) in album_artists.iter().enumerate() {
        let mb_artist_id = (tags.mb_album_artist_ids.len() == album_artists.len())
            .then(|| tags.mb_album_artist_ids[idx].clone());
        credits.push(Credit {
            name: name.clone(),
            role: CreditRole::AlbumArtist,
            instrument: None,
            mb_artist_id,
        });
    }

    if let Some(orig) = &tags.original_composer {
        for (name, instrument) in extract_role_people(std::slice::from_ref(orig)) {
            credits.push(Credit {
                name,
                role: CreditRole::OriginalComposer,
                instrument,
                mb_artist_id: None,
            });
        }
    }

    for (role, values) in &tags.role_tags {
        for (name, instrument) in extract_role_people(values) {
            credits.push(Credit {
                name,
                role: *role,
                instrument,
                mb_artist_id: None,
            });
        }
    }

    credits
}

pub fn infer_idiom_and_attrs(rel_path: &str, tags: &RawTags) -> (Idiom, Vec<(String, String)>) {
    let lower_path = rel_path.to_ascii_lowercase();
    let mut attrs = Vec::new();

    if lower_path.starts_with("soundtracks/games/") {
        attrs.push(("soundtrack".to_string(), "game".to_string()));
        return (Idiom::Score, attrs);
    }
    if lower_path.starts_with("soundtracks/scores/") {
        attrs.push(("soundtrack".to_string(), "score".to_string()));
        return (Idiom::Score, attrs);
    }
    if lower_path.starts_with("soundtracks/") {
        attrs.push(("soundtrack".to_string(), "score".to_string()));
        return (Idiom::Score, attrs);
    }
    if lower_path.contains("/singles/") {
        return (Idiom::Single, attrs);
    }
    if lower_path.starts_with("compilations/") {
        return (Idiom::Compilation, attrs);
    }

    let genre_folded = tags
        .genre
        .as_deref()
        .map(fold_search_text)
        .unwrap_or_default();
    if lower_path.ends_with(".m4b")
        || genre_folded.contains("audiobook")
        || genre_folded.contains("podcast")
        || genre_folded.contains("spoken")
    {
        return (Idiom::Spoken, attrs);
    }
    if genre_folded.contains("soundtrack")
        || genre_folded.contains("video game")
        || genre_folded.contains("game music")
        || genre_folded.contains("film score")
        || genre_folded == "score"
    {
        return (Idiom::Score, attrs);
    }
    if tags.work.is_some()
        || genre_folded.contains("classical")
        || genre_folded.contains("baroque")
        || genre_folded.contains("symphon")
        || genre_folded.contains("chamber")
        || genre_folded.contains("opera")
    {
        return (Idiom::Classical, attrs);
    }
    if genre_folded.contains("live") {
        return (Idiom::Live, attrs);
    }
    if tags
        .album_artist
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case("various artists"))
    {
        return (Idiom::Compilation, attrs);
    }

    (Idiom::Album, attrs)
}

pub fn into_scanned_track(
    rel_path: String,
    size_bytes: u64,
    mtime_secs: i64,
    head_hash: String,
    art_path: Option<String>,
    tags: RawTags,
) -> ScannedTrack {
    let dir_hint = Path::new(&rel_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let fallback_title = Path::new(&rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(strip_leading_track_num)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled".to_string());

    let fallback_album = Path::new(&rel_path)
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown Album")
        .to_string();

    let (idiom, inferred_release_attrs) = infer_idiom_and_attrs(&rel_path, &tags);
    let credits = build_credits(&tags);

    let title = tags.title.unwrap_or(fallback_title);
    let artist = tags
        .artist
        .or_else(|| tags.album_artist.clone())
        .unwrap_or_else(|| "Unknown Artist".to_string());
    let album_artist = tags.album_artist.unwrap_or_else(|| artist.clone());
    let album = tags.album.unwrap_or(fallback_album);

    let work_composer = tags.original_composer.clone().or_else(|| {
        credits
            .iter()
            .find(|c| c.role == CreditRole::Composer)
            .map(|c| c.name.clone())
    });

    ScannedTrack {
        rel_path,
        dir_hint,
        size_bytes,
        mtime_secs,
        head_hash,
        title,
        artist,
        album_artist,
        album,
        genre: tags.genre,
        disc_number: tags.disc_number,
        disc_total: tags.disc_total,
        track_number: tags.track_number,
        track_total: tags.track_total,
        work: tags.work,
        work_composer,
        mb_work_id: tags.mb_work_id,
        movement: tags.movement,
        movement_number: tags.movement_number,
        year: tags.year,
        original_year: tags.original_year,
        idiom,
        label: tags.label,
        catalog_number: tags.catalog_number,
        length_ms: tags.length_ms,
        format: tags.format.unwrap_or(AudioFormat::Other("unknown".into())),
        lossless: tags.lossless,
        sample_rate: tags.sample_rate,
        bit_depth: tags.bit_depth,
        channels: tags.channels,
        bitrate_kbps: tags.bitrate_kbps,
        isrc: tags.isrc,
        mb_recording_id: tags.mb_recording_id,
        mb_track_id: tags.mb_track_id,
        mb_release_id: tags.mb_release_id,
        mb_release_group_id: tags.mb_release_group_id,
        acoustid_id: tags.acoustid_id,
        art_path,
        credits,
        inferred_release_attrs,
    }
}

fn strip_leading_track_num(stem: &str) -> String {
    let trimmed = stem.trim();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 3 || i >= bytes.len() {
        return trimmed.to_string();
    }
    let rest = &trimmed[i..];
    if let Some(after) = rest
        .strip_prefix(" - ")
        .or_else(|| rest.strip_prefix(". "))
        .or_else(|| rest.strip_prefix(' '))
    {
        let clean = after.trim();
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    trimmed.to_string()
}

fn credit_tags(
    tag: &lofty::tag::Tag,
    single: ItemKey,
    multiple: ItemKey,
    people: &mut Vec<String>,
) -> Option<String> {
    let written = distinct_values(tag.get_strings(single));
    *people = distinct_values(tag.get_strings(multiple))
        .into_iter()
        .map(str::to_owned)
        .collect();
    if people.is_empty() && written.len() > 1 {
        *people = written.iter().map(|s| (*s).to_owned()).collect();
    }
    if written.is_empty() {
        (!people.is_empty()).then(|| people.join("; "))
    } else {
        Some(written.join("; "))
    }
}

/// Trimmed, non-empty values in first-seen order, each once. A file tagged by several tools holds
/// one name under several keys (`ALBUMARTIST` and `ALBUM ARTIST`), which lofty reads as repeated
/// values of one key.
fn distinct_values<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for value in values.map(str::trim) {
        if !value.is_empty() && !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

fn split_mbids(values: Vec<String>) -> Vec<String> {
    values
        .iter()
        .flat_map(|v| v.split(['/', ';']))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_year_prefix(raw: &str) -> Option<i32> {
    let prefix = raw.trim().get(..4)?;
    prefix.parse::<i32>().ok().filter(|&y| y > 0)
}

fn vorbis_comment(path: &Path, file_type: FileType, key: &str) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(false);
    let comments = match file_type {
        FileType::Flac => lofty::flac::FlacFile::read_from(&mut file, options)
            .ok()?
            .vorbis_comments()?
            .clone(),
        FileType::Vorbis => lofty::ogg::VorbisFile::read_from(&mut file, options)
            .ok()?
            .vorbis_comments()
            .clone(),
        FileType::Opus => lofty::ogg::OpusFile::read_from(&mut file, options)
            .ok()?
            .vorbis_comments()
            .clone(),
        FileType::Speex => lofty::ogg::SpeexFile::read_from(&mut file, options)
            .ok()?
            .vorbis_comments()
            .clone(),
        _ => return None,
    };
    let values: Vec<&str> = comments
        .get_all(key)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    (!values.is_empty()).then(|| values.join("; "))
}

fn wavpack_lossless(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    lofty::wavpack::WavPackFile::read_from(&mut file, ParseOptions::new())
        .is_ok_and(|w| w.properties().is_lossless())
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Explicit per-field edit operation for `clio retag`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldEdit<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

impl<T: Clone> FieldEdit<T> {
    pub fn apply(&self, current: &Option<T>) -> Option<T> {
        match self {
            Self::Keep => current.clone(),
            Self::Set(val) => Some(val.clone()),
            Self::Clear => None,
        }
    }
}

/// Snapshot of writable canonical tags captured before/after a write for preview and undo.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TagSnapshot {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i32>,
    pub original_year: Option<i32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub work: Option<String>,
    pub movement: Option<String>,
    pub movement_number: Option<u32>,
    pub composer: Option<String>,
    pub original_composer: Option<String>,
    pub conductor: Option<String>,
    pub arranger: Option<String>,
    pub lyricist: Option<String>,
    pub producer: Option<String>,
    pub engineer: Option<String>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub isrc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TagPatch {
    pub title: FieldEdit<String>,
    pub artist: FieldEdit<String>,
    pub album_artist: FieldEdit<String>,
    pub album: FieldEdit<String>,
    pub genre: FieldEdit<String>,
    pub year: FieldEdit<i32>,
    pub original_year: FieldEdit<i32>,
    pub track_number: FieldEdit<u32>,
    pub track_total: FieldEdit<u32>,
    pub disc_number: FieldEdit<u32>,
    pub disc_total: FieldEdit<u32>,
    pub work: FieldEdit<String>,
    pub movement: FieldEdit<String>,
    pub movement_number: FieldEdit<u32>,
    pub composer: FieldEdit<String>,
    pub original_composer: FieldEdit<String>,
    pub conductor: FieldEdit<String>,
    pub arranger: FieldEdit<String>,
    pub lyricist: FieldEdit<String>,
    pub producer: FieldEdit<String>,
    pub engineer: FieldEdit<String>,
    pub label: FieldEdit<String>,
    pub catalog_number: FieldEdit<String>,
    pub isrc: FieldEdit<String>,
}

impl TagPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn apply_to(&self, before: &TagSnapshot) -> TagSnapshot {
        TagSnapshot {
            title: self.title.apply(&before.title),
            artist: self.artist.apply(&before.artist),
            album_artist: self.album_artist.apply(&before.album_artist),
            album: self.album.apply(&before.album),
            genre: self.genre.apply(&before.genre),
            year: self.year.apply(&before.year),
            original_year: self.original_year.apply(&before.original_year),
            track_number: self.track_number.apply(&before.track_number),
            track_total: self.track_total.apply(&before.track_total),
            disc_number: self.disc_number.apply(&before.disc_number),
            disc_total: self.disc_total.apply(&before.disc_total),
            work: self.work.apply(&before.work),
            movement: self.movement.apply(&before.movement),
            movement_number: self.movement_number.apply(&before.movement_number),
            composer: self.composer.apply(&before.composer),
            original_composer: self.original_composer.apply(&before.original_composer),
            conductor: self.conductor.apply(&before.conductor),
            arranger: self.arranger.apply(&before.arranger),
            lyricist: self.lyricist.apply(&before.lyricist),
            producer: self.producer.apply(&before.producer),
            engineer: self.engineer.apply(&before.engineer),
            label: self.label.apply(&before.label),
            catalog_number: self.catalog_number.apply(&before.catalog_number),
            isrc: self.isrc.apply(&before.isrc),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagFieldDiff {
    pub field: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl TagSnapshot {
    pub fn from_raw(raw: &RawTags) -> Self {
        let role_str = |role: CreditRole| -> Option<String> {
            let joined: Vec<&str> = raw
                .role_tags
                .iter()
                .filter(|(r, _)| *r == role)
                .flat_map(|(_, vals)| vals.iter().map(String::as_str))
                .collect();
            (!joined.is_empty()).then(|| joined.join("; "))
        };
        Self {
            title: raw.title.clone(),
            artist: raw.artist.clone(),
            album_artist: raw.album_artist.clone(),
            album: raw.album.clone(),
            genre: raw.genre.clone(),
            year: raw.year,
            original_year: raw.original_year,
            track_number: raw.track_number,
            track_total: raw.track_total,
            disc_number: raw.disc_number,
            disc_total: raw.disc_total,
            work: raw.work.clone(),
            movement: raw.movement.clone(),
            movement_number: raw.movement_number,
            composer: role_str(CreditRole::Composer),
            original_composer: raw.original_composer.clone(),
            conductor: role_str(CreditRole::Conductor),
            arranger: role_str(CreditRole::Arranger),
            lyricist: role_str(CreditRole::Lyricist),
            producer: role_str(CreditRole::Producer),
            engineer: role_str(CreditRole::Engineer),
            label: raw.label.clone(),
            catalog_number: raw.catalog_number.clone(),
            isrc: raw.isrc.clone(),
        }
    }

    pub fn diff(before: &Self, after: &Self) -> Vec<TagFieldDiff> {
        let mut diffs = Vec::new();
        macro_rules! push_str {
            ($name:literal, $field:ident) => {
                if before.$field != after.$field {
                    diffs.push(TagFieldDiff {
                        field: $name.to_string(),
                        before: before.$field.clone(),
                        after: after.$field.clone(),
                    });
                }
            };
        }
        macro_rules! push_num {
            ($name:literal, $field:ident) => {
                if before.$field != after.$field {
                    diffs.push(TagFieldDiff {
                        field: $name.to_string(),
                        before: before.$field.map(|v| v.to_string()),
                        after: after.$field.map(|v| v.to_string()),
                    });
                }
            };
        }
        push_str!("title", title);
        push_str!("artist", artist);
        push_str!("album_artist", album_artist);
        push_str!("album", album);
        push_str!("genre", genre);
        push_num!("year", year);
        push_num!("original_year", original_year);
        push_num!("track_number", track_number);
        push_num!("track_total", track_total);
        push_num!("disc_number", disc_number);
        push_num!("disc_total", disc_total);
        push_str!("work", work);
        push_str!("movement", movement);
        push_num!("movement_number", movement_number);
        push_str!("composer", composer);
        push_str!("original_composer", original_composer);
        push_str!("conductor", conductor);
        push_str!("arranger", arranger);
        push_str!("lyricist", lyricist);
        push_str!("producer", producer);
        push_str!("engineer", engineer);
        push_str!("label", label);
        push_str!("catalog_number", catalog_number);
        push_str!("isrc", isrc);
        diffs
    }
}

/// Writes only the tag fields that changed between `before` and `after`, preserving
/// embedded cover art and all untouched frames.
pub fn write_tag_snapshot(
    path: &Path,
    before: &TagSnapshot,
    after: &TagSnapshot,
) -> Result<(), TagError> {
    if before == after {
        return Ok(());
    }

    let mut tagged = Probe::open(path)
        .map_err(|e| tag_err(path, e))?
        .read()
        .map_err(|e| tag_err(path, e))?;

    let file_type = tagged.file_type();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
    }
    let tag = tagged
        .primary_tag_mut()
        .ok_or_else(|| tag_msg(path, "file format does not support writable tags"))?;

    if before.title != after.title {
        match &after.title {
            Some(v) => tag.set_title(v.clone()),
            None => tag.remove_title(),
        }
    }
    if before.artist != after.artist {
        tag.remove_key(ItemKey::TrackArtists);
        set_or_remove_text(tag, ItemKey::TrackArtist, after.artist.as_deref());
    }
    if before.album_artist != after.album_artist {
        tag.remove_key(ItemKey::AlbumArtists);
        set_or_remove_text(tag, ItemKey::AlbumArtist, after.album_artist.as_deref());
    }
    if before.album != after.album {
        match &after.album {
            Some(v) => tag.set_album(v.clone()),
            None => tag.remove_album(),
        }
    }
    if before.genre != after.genre {
        match &after.genre {
            Some(v) => tag.set_genre(v.clone()),
            None => tag.remove_genre(),
        }
    }
    if before.year != after.year {
        tag.remove_key(ItemKey::Year);
        let year_str = after.year.map(|y| y.to_string());
        set_or_remove_text(tag, ItemKey::RecordingDate, year_str.as_deref());
    }
    if before.original_year != after.original_year {
        let year_str = after.original_year.map(|y| y.to_string());
        set_or_remove_text(tag, ItemKey::OriginalReleaseDate, year_str.as_deref());
    }
    if before.track_number != after.track_number {
        match after.track_number {
            Some(n) => tag.set_track(n),
            None => tag.remove_track(),
        }
    }
    if before.track_total != after.track_total {
        match after.track_total {
            Some(n) => tag.set_track_total(n),
            None => tag.remove_track_total(),
        }
    }
    if before.disc_number != after.disc_number {
        match after.disc_number {
            Some(n) => tag.set_disk(n),
            None => tag.remove_disk(),
        }
    }
    if before.disc_total != after.disc_total {
        match after.disc_total {
            Some(n) => tag.set_disk_total(n),
            None => tag.remove_disk_total(),
        }
    }
    if before.work != after.work {
        set_or_remove_text(tag, ItemKey::Work, after.work.as_deref());
    }
    if before.movement != after.movement {
        set_or_remove_text(tag, ItemKey::Movement, after.movement.as_deref());
    }
    if before.movement_number != after.movement_number {
        let num = after.movement_number.map(|n| n.to_string());
        set_or_remove_text(tag, ItemKey::MovementNumber, num.as_deref());
    }
    if before.composer != after.composer {
        set_or_remove_text(tag, ItemKey::Composer, after.composer.as_deref());
    }
    if before.conductor != after.conductor {
        set_or_remove_text(tag, ItemKey::Conductor, after.conductor.as_deref());
    }
    if before.arranger != after.arranger {
        set_or_remove_text(tag, ItemKey::Arranger, after.arranger.as_deref());
    }
    if before.lyricist != after.lyricist {
        set_or_remove_text(tag, ItemKey::Lyricist, after.lyricist.as_deref());
    }
    if before.producer != after.producer {
        set_or_remove_text(tag, ItemKey::Producer, after.producer.as_deref());
    }
    if before.engineer != after.engineer {
        set_or_remove_text(tag, ItemKey::Engineer, after.engineer.as_deref());
    }
    if before.label != after.label {
        set_or_remove_text(tag, ItemKey::Label, after.label.as_deref());
    }
    if before.catalog_number != after.catalog_number {
        set_or_remove_text(tag, ItemKey::CatalogNumber, after.catalog_number.as_deref());
    }
    if before.isrc != after.isrc {
        set_or_remove_text(tag, ItemKey::Isrc, after.isrc.as_deref());
    }

    tagged
        .save_to_path(path, WriteOptions::default())
        .map_err(|e| tag_err(path, e))?;

    if before.original_composer != after.original_composer
        && matches!(
            file_type,
            FileType::Flac | FileType::Vorbis | FileType::Opus | FileType::Speex
        )
    {
        write_vorbis_comment(
            path,
            file_type,
            "ORIGINAL_COMPOSER",
            after.original_composer.as_deref(),
        )?;
    }

    Ok(())
}

/// Writes full MusicBrainz-aligned catalog metadata (tags, works, credits, MBIDs, AcoustID)
/// and optionally embeds front cover art into `path`.
pub fn write_catalog_tags(
    path: &Path,
    release: &CatalogRelease,
    track: &CatalogTrack,
    acoustid_id: Option<&str>,
    cover: Option<&CoverArt>,
    embed_art: bool,
) -> Result<(), TagError> {
    let mut tagged = Probe::open(path)
        .map_err(|e| tag_err(path, e))?
        .read()
        .map_err(|e| tag_err(path, e))?;

    let file_type = tagged.file_type();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
    }
    let tag = tagged
        .primary_tag_mut()
        .ok_or_else(|| tag_msg(path, "file format does not support writable tags"))?;

    tag.set_title(track.title.clone());
    set_or_remove_text(tag, ItemKey::TrackArtist, Some(&track.artist));
    tag.remove_key(ItemKey::TrackArtists);
    if track.artists.len() > 1 {
        for a in &track.artists {
            tag.push(TagItem::new(
                ItemKey::TrackArtists,
                ItemValue::Text(a.clone()),
            ));
        }
    }

    set_or_remove_text(tag, ItemKey::AlbumArtist, Some(&release.album_artist));
    tag.remove_key(ItemKey::AlbumArtists);
    if release.album_artists.len() > 1 {
        for a in &release.album_artists {
            tag.push(TagItem::new(
                ItemKey::AlbumArtists,
                ItemValue::Text(a.clone()),
            ));
        }
    }

    tag.set_album(release.title.clone());
    tag.set_track(track.track_number);
    tag.set_track_total(track.track_total);
    tag.set_disk(track.disc_number);
    tag.set_disk_total(track.disc_total);

    if let Some(y) = release.year {
        tag.remove_key(ItemKey::Year);
        set_or_remove_text(tag, ItemKey::RecordingDate, Some(&y.to_string()));
    }
    if let Some(oy) = release.original_year {
        set_or_remove_text(tag, ItemKey::OriginalReleaseDate, Some(&oy.to_string()));
    }
    if let Some(label) = &release.label {
        set_or_remove_text(tag, ItemKey::Label, Some(label));
    }
    if let Some(cat) = &release.catalog_number {
        set_or_remove_text(tag, ItemKey::CatalogNumber, Some(cat));
    }
    if let Some(isrc) = &track.isrc {
        set_or_remove_text(tag, ItemKey::Isrc, Some(isrc));
    }
    if let Some(work) = &track.work {
        set_or_remove_text(tag, ItemKey::Work, Some(work));
    }

    // MusicBrainz & AcoustID identifiers
    set_or_remove_text(
        tag,
        ItemKey::MusicBrainzReleaseId,
        Some(&release.mb_release_id),
    );
    if let Some(rg) = &release.mb_release_group_id {
        set_or_remove_text(tag, ItemKey::MusicBrainzReleaseGroupId, Some(rg));
    }
    if let Some(rec) = &track.mb_recording_id {
        set_or_remove_text(tag, ItemKey::MusicBrainzRecordingId, Some(rec));
    }
    if let Some(tid) = &track.mb_track_id {
        set_or_remove_text(tag, ItemKey::MusicBrainzTrackId, Some(tid));
    }
    if let Some(wid) = &track.mb_work_id {
        set_or_remove_text(tag, ItemKey::MusicBrainzWorkId, Some(wid));
    }
    if !track.mb_artist_ids.is_empty() {
        tag.remove_key(ItemKey::MusicBrainzArtistId);
        for id in &track.mb_artist_ids {
            tag.push(TagItem::new(
                ItemKey::MusicBrainzArtistId,
                ItemValue::Text(id.clone()),
            ));
        }
    }
    if !release.mb_album_artist_ids.is_empty() {
        tag.remove_key(ItemKey::MusicBrainzReleaseArtistId);
        for id in &release.mb_album_artist_ids {
            tag.push(TagItem::new(
                ItemKey::MusicBrainzReleaseArtistId,
                ItemValue::Text(id.clone()),
            ));
        }
    }
    if let Some(aid) = acoustid_id {
        set_or_remove_text(tag, ItemKey::AcoustId, Some(aid));
    }

    // Structured role credits
    for (key, role) in ROLE_KEYS {
        let matching: Vec<String> = track
            .credits
            .iter()
            .filter(|c| c.role == role)
            .map(|c| match &c.instrument {
                Some(inst) => format!("{} ({inst})", c.name),
                None => c.name.clone(),
            })
            .collect();
        if !matching.is_empty() {
            tag.remove_key(key);
            for val in matching {
                tag.push(TagItem::new(key, ItemValue::Text(val)));
            }
        }
    }

    if embed_art && let Some(art) = cover {
        let mime = if art.mime_type == "image/png" {
            MimeType::Png
        } else {
            MimeType::Jpeg
        };
        tag.remove_picture_type(PictureType::CoverFront);
        tag.push_picture(
            Picture::unchecked(art.bytes.clone())
                .pic_type(PictureType::CoverFront)
                .mime_type(mime)
                .build(),
        );
    }

    tagged
        .save_to_path(path, WriteOptions::default())
        .map_err(|e| tag_err(path, e))?;

    if let Some(orig_comp) = &track.work_composer
        && matches!(
            file_type,
            FileType::Flac | FileType::Vorbis | FileType::Opus | FileType::Speex
        )
    {
        write_vorbis_comment(path, file_type, "ORIGINAL_COMPOSER", Some(orig_comp))?;
    }

    Ok(())
}

fn set_or_remove_text(tag: &mut Tag, key: ItemKey, value: Option<&str>) {
    tag.remove_key(key);
    if let Some(val) = value {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            tag.insert_text(key, trimmed.to_string());
        }
    }
}

fn write_vorbis_comment(
    path: &Path,
    file_type: FileType,
    key: &str,
    value: Option<&str>,
) -> Result<(), TagError> {
    let mut file = File::open(path).map_err(|e| tag_err(path, e))?;
    let options = ParseOptions::new();
    match file_type {
        FileType::Flac => {
            let mut flac = lofty::flac::FlacFile::read_from(&mut file, options)
                .map_err(|e| tag_err(path, e))?;
            drop(file);
            let comments = flac
                .vorbis_comments_mut()
                .ok_or_else(|| tag_msg(path, "FLAC missing Vorbis comments block"))?;
            comments.remove(key).for_each(drop);
            if let Some(val) = value.map(str::trim).filter(|v| !v.is_empty()) {
                comments.insert(key.to_string(), val.to_string());
            }
            flac.save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))?;
        }
        FileType::Vorbis => {
            let mut vorbis = lofty::ogg::VorbisFile::read_from(&mut file, options)
                .map_err(|e| tag_err(path, e))?;
            drop(file);
            let comments = vorbis.vorbis_comments_mut();
            comments.remove(key).for_each(drop);
            if let Some(val) = value.map(str::trim).filter(|v| !v.is_empty()) {
                comments.insert(key.to_string(), val.to_string());
            }
            vorbis
                .save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))?;
        }
        FileType::Opus => {
            let mut opus = lofty::ogg::OpusFile::read_from(&mut file, options)
                .map_err(|e| tag_err(path, e))?;
            drop(file);
            let comments = opus.vorbis_comments_mut();
            comments.remove(key).for_each(drop);
            if let Some(val) = value.map(str::trim).filter(|v| !v.is_empty()) {
                comments.insert(key.to_string(), val.to_string());
            }
            opus.save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))?;
        }
        FileType::Speex => {
            let mut speex = lofty::ogg::SpeexFile::read_from(&mut file, options)
                .map_err(|e| tag_err(path, e))?;
            drop(file);
            let comments = speex.vorbis_comments_mut();
            comments.remove(key).for_each(drop);
            if let Some(val) = value.map(str::trim).filter(|v| !v.is_empty()) {
                comments.insert(key.to_string(), val.to_string());
            }
            speex
                .save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))?;
        }
        _ => {}
    }
    Ok(())
}

fn tag_err(path: &Path, err: impl std::error::Error) -> TagError {
    let mut message = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        message.push_str(": ");
        message.push_str(&src.to_string());
        cur = src.source();
    }
    TagError {
        path: path.display().to_string(),
        message,
    }
}

fn tag_msg(path: &Path, message: impl Into<String>) -> TagError {
    TagError {
        path: path.display().to_string(),
        message: message.into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lofty::prelude::TagExt;
    use lofty::tag::{ItemValue, TagItem, TagType};
    use std::io::Write;
    use tempfile::TempDir;

    /// Builds a valid minimal 16-bit 44.1 kHz stereo PCM WAV file (0.1 s silence).
    pub(crate) fn write_minimal_wav(path: &Path) {
        let num_samples: u32 = 4410;
        let data_len: u32 = num_samples * 4;
        let riff_len: u32 = 36 + data_len;
        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_len.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&2u16.to_le_bytes()).unwrap(); // stereo
        f.write_all(&44100u32.to_le_bytes()).unwrap();
        f.write_all(&(44100u32 * 4).to_le_bytes()).unwrap();
        f.write_all(&4u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_len as usize]).unwrap();
    }

    /// Builds a valid minimal 24-bit 96 kHz stereo FLAC header (fLaC + STREAMINFO).
    pub(crate) fn write_minimal_flac(path: &Path) {
        let mut bytes = Vec::with_capacity(42);
        bytes.extend_from_slice(b"fLaC");
        // Last metadata block flag (0x80) | STREAMINFO (0x00), length = 34 bytes
        bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        bytes.extend_from_slice(&4096u16.to_be_bytes());
        bytes.extend_from_slice(&4096u16.to_be_bytes());
        bytes.extend_from_slice(&[0; 6]);
        let packed: u64 = (96_000u64 << 44) | (1u64 << 41) | (23u64 << 36) | 96_000u64;
        bytes.extend_from_slice(&packed.to_be_bytes());
        // 16-byte MD5 signature
        bytes.extend_from_slice(&[0; 16]);
        // Minimal audio payload after metadata blocks (matches real FLAC layout where metadata precedes frames).
        bytes.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x04, 0x00, 0x00, 0x00, 0x00]);
        let mut f = File::create(path).unwrap();
        f.write_all(&bytes).unwrap();
    }

    #[test]
    fn reads_flac_vorbis_tags_credits_works_and_audio_props() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Aria.flac");
        write_minimal_flac(&file);

        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title("Aria".to_string());
        tag.set_artist("Glenn Gould".to_string());
        tag.set_album("Goldberg Variations, BWV 988".to_string());
        tag.set_track(1);
        tag.set_track_total(32);
        tag.set_disk(1);
        tag.insert_text(ItemKey::AlbumArtist, "Glenn Gould".to_string());
        tag.insert_text(ItemKey::Composer, "Johann Sebastian Bach".to_string());
        tag.insert_text(ItemKey::Work, "Goldberg Variations, BWV 988".to_string());
        tag.insert_text(ItemKey::Movement, "Aria".to_string());
        tag.insert_text(ItemKey::RecordingDate, "1981".to_string());
        tag.insert_text(ItemKey::Label, "CBS Masterworks".to_string());
        tag.push(TagItem::new(
            ItemKey::Performer,
            ItemValue::Text("Glenn Gould (piano)".to_string()),
        ));
        tag.save_to_path(&file, WriteOptions::default()).unwrap();

        let raw = read_tags(&file).unwrap();
        assert_eq!(raw.title.as_deref(), Some("Aria"));
        assert_eq!(raw.year, Some(1981));
        assert_eq!(raw.work.as_deref(), Some("Goldberg Variations, BWV 988"));
        assert_eq!(raw.label.as_deref(), Some("CBS Masterworks"));
        assert_eq!(raw.format, Some(AudioFormat::Flac));
        assert!(raw.lossless);
        assert_eq!(raw.sample_rate, Some(96_000));
        assert_eq!(raw.bit_depth, Some(24));
        assert_eq!(raw.length_ms, 1000);

        let credits = build_credits(&raw);
        assert!(
            credits
                .iter()
                .any(|c| c.role == CreditRole::Composer && c.name == "Johann Sebastian Bach")
        );
        assert!(credits.iter().any(|c| {
            c.role == CreditRole::Performer
                && c.name == "Glenn Gould"
                && c.instrument.as_deref() == Some("piano")
        }));
    }

    #[test]
    fn a_name_under_several_artist_keys_reads_once() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Passacaglia.flac");
        write_minimal_flac(&file);

        let mut comments = lofty::ogg::tag::VorbisComments::default();
        for (key, value) in [
            ("ALBUMARTIST", "Anton Webern"),
            ("ALBUM ARTIST", "Anton Webern"),
            ("ALBUMARTIST", "Pierre Boulez"),
        ] {
            comments.push(key.to_string(), value.to_string());
        }
        comments
            .save_to_path(&file, WriteOptions::default())
            .unwrap();

        let raw = read_tags(&file).unwrap();
        assert_eq!(
            raw.album_artist.as_deref(),
            Some("Anton Webern; Pierre Boulez")
        );
    }

    #[test]
    fn infers_nas_depth5_soundtrack_idioms_and_attrs() {
        let tags = RawTags::default();
        let (idiom, attrs) =
            infer_idiom_and_attrs("Soundtracks/Games/T/Tyranny/01 Main.flac", &tags);
        assert_eq!(idiom, Idiom::Score);
        assert_eq!(attrs, vec![("soundtrack".to_string(), "game".to_string())]);

        let (idiom2, attrs2) = infer_idiom_and_attrs("Artists/B/Bach/Singles/Prelude.flac", &tags);
        assert_eq!(idiom2, Idiom::Single);
        assert!(attrs2.is_empty());
    }

    #[test]
    fn write_tag_snapshot_updates_selected_fields_and_reverts_cleanly() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Aria.flac");
        write_minimal_flac(&file);

        let mut initial = Tag::new(TagType::VorbisComments);
        initial.set_title("Aria".to_string());
        initial.set_artist("Glenn Gould".to_string());
        initial.set_album("Goldberg Variations".to_string());
        initial.insert_text(ItemKey::RecordingDate, "1955".to_string());
        initial.push(TagItem::new(
            ItemKey::Performer,
            ItemValue::Text("Glenn Gould (piano)".to_string()),
        ));
        initial
            .save_to_path(&file, WriteOptions::default())
            .unwrap();

        let before = TagSnapshot::from_raw(&read_tags(&file).unwrap());
        let patch = TagPatch {
            year: FieldEdit::Set(1981),
            work: FieldEdit::Set("Goldberg Variations, BWV 988".to_string()),
            original_composer: FieldEdit::Set("Johann Sebastian Bach".to_string()),
            ..Default::default()
        };
        let after = patch.apply_to(&before);
        let diffs = TagSnapshot::diff(&before, &after);
        assert_eq!(diffs.len(), 3);

        write_tag_snapshot(&file, &before, &after).unwrap();
        let updated_raw = read_tags(&file).unwrap();
        assert_eq!(updated_raw.year, Some(1981));
        assert_eq!(
            updated_raw.work.as_deref(),
            Some("Goldberg Variations, BWV 988")
        );
        assert_eq!(
            updated_raw.original_composer.as_deref(),
            Some("Johann Sebastian Bach")
        );
        // Untouched performer credit must survive write-back intact.
        assert!(
            build_credits(&updated_raw)
                .iter()
                .any(|c| c.role == CreditRole::Performer && c.name == "Glenn Gould")
        );

        // Undo by swapping after -> before.
        write_tag_snapshot(&file, &after, &before).unwrap();
        let reverted = TagSnapshot::from_raw(&read_tags(&file).unwrap());
        assert_eq!(reverted, before);
    }
}
