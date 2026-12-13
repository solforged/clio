use crate::model::{
    AudioFormat, Credit, CreditRole, Idiom, extract_people, extract_role_people, fold_search_text,
    name_key, needs_explicit_artist_tag, normalize_iso_date, parse_year_prefix,
};
use crate::provider::{CatalogRelease, CatalogTrack, CoverArt};
use crate::store::ScannedTrack;
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
use lofty::prelude::{Accessor, ItemKey, MergeTag, SplitTag, TagExt};
use lofty::probe::Probe;
use lofty::tag::{ItemValue, Tag, TagItem};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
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
    pub release_date: Option<String>,
    pub original_year: Option<i32>,
    pub original_release_date: Option<String>,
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
    let mut probe = Probe::open(path)
        .map_err(|e| tag_err(path, e))?
        .options(options);
    if probe.file_type().is_none() {
        probe = probe.guess_file_type().map_err(|e| tag_err(path, e))?;
    }
    let (tagged, original_composer, wavpack_is_lossless) = match probe.file_type() {
        Some(FileType::Flac) => {
            let mut reader = probe.into_inner();
            let flac = lofty::flac::FlacFile::read_from(&mut reader, options)
                .map_err(|e| tag_err(path, e))?;
            let orig = flac
                .vorbis_comments()
                .and_then(|vc| read_vorbis_comment(vc, "ORIGINAL_COMPOSER"));
            (TaggedFile::from(flac), orig, None)
        }
        Some(FileType::Vorbis) => {
            let mut reader = probe.into_inner();
            let vorbis = lofty::ogg::VorbisFile::read_from(&mut reader, options)
                .map_err(|e| tag_err(path, e))?;
            let orig = read_vorbis_comment(vorbis.vorbis_comments(), "ORIGINAL_COMPOSER");
            (TaggedFile::from(vorbis), orig, None)
        }
        Some(FileType::Opus) => {
            let mut reader = probe.into_inner();
            let opus = lofty::ogg::OpusFile::read_from(&mut reader, options)
                .map_err(|e| tag_err(path, e))?;
            let orig = read_vorbis_comment(opus.vorbis_comments(), "ORIGINAL_COMPOSER");
            (TaggedFile::from(opus), orig, None)
        }
        Some(FileType::Speex) => {
            let mut reader = probe.into_inner();
            let speex = lofty::ogg::SpeexFile::read_from(&mut reader, options)
                .map_err(|e| tag_err(path, e))?;
            let orig = read_vorbis_comment(speex.vorbis_comments(), "ORIGINAL_COMPOSER");
            (TaggedFile::from(speex), orig, None)
        }
        Some(FileType::WavPack) => {
            let mut reader = probe.into_inner();
            let wp = lofty::wavpack::WavPackFile::read_from(&mut reader, options)
                .map_err(|e| tag_err(path, e))?;
            let lossless = wp.properties().is_lossless();
            (TaggedFile::from(wp), None, Some(lossless))
        }
        _ => (probe.read().map_err(|e| tag_err(path, e))?, None, None),
    };

    let file_type = tagged.file_type();
    let props = tagged.properties();
    let lossless = match file_type {
        FileType::WavPack => wavpack_is_lossless.unwrap_or(false),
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
        original_composer,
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

    let raw_date = single(ItemKey::RecordingDate)
        .or_else(|| single(ItemKey::ReleaseDate))
        .or_else(|| single(ItemKey::Year));
    out.release_date = raw_date
        .as_deref()
        .and_then(normalize_iso_date)
        .or_else(|| {
            tag.date()
                .filter(|d| d.year > 0)
                .map(|d| d.to_string())
                .and_then(|s| normalize_iso_date(&s))
        });
    out.year = out
        .release_date
        .as_deref()
        .and_then(parse_year_prefix)
        .or_else(|| tag.date().map(|d| i32::from(d.year)).filter(|&y| y > 0))
        .or_else(|| raw_date.as_deref().and_then(parse_year_prefix));

    let raw_orig_date = single(ItemKey::OriginalReleaseDate);
    out.original_release_date = raw_orig_date.as_deref().and_then(normalize_iso_date);
    out.original_year = out
        .original_release_date
        .as_deref()
        .and_then(parse_year_prefix)
        .or_else(|| raw_orig_date.as_deref().and_then(parse_year_prefix));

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
        let names: Vec<&str> = credits
            .iter()
            .filter(|c| c.role == CreditRole::Composer)
            .map(|c| c.name.as_str())
            .collect();
        (!names.is_empty()).then(|| names.join("; "))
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
        release_date: tags.release_date,
        original_year: tags.original_year,
        original_release_date: tags.original_release_date,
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

fn read_vorbis_comment(comments: &VorbisComments, key: &str) -> Option<String> {
    let values: Vec<&str> = comments
        .get_all(key)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    (!values.is_empty()).then(|| values.join("; "))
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
    #[serde(default)]
    pub release_date: Option<String>,
    pub original_year: Option<i32>,
    #[serde(default)]
    pub original_release_date: Option<String>,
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
        let year = self.year.apply(&before.year);
        let release_date = match self.year {
            FieldEdit::Keep => before.release_date.clone(),
            FieldEdit::Set(y) => Some(format!("{y:04}")),
            FieldEdit::Clear => None,
        };
        let original_year = self.original_year.apply(&before.original_year);
        let original_release_date = match self.original_year {
            FieldEdit::Keep => before.original_release_date.clone(),
            FieldEdit::Set(y) => Some(format!("{y:04}")),
            FieldEdit::Clear => None,
        };
        TagSnapshot {
            title: self.title.apply(&before.title),
            artist: self.artist.apply(&before.artist),
            album_artist: self.album_artist.apply(&before.album_artist),
            album: self.album.apply(&before.album),
            genre: self.genre.apply(&before.genre),
            year,
            release_date,
            original_year,
            original_release_date,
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
            release_date: raw.release_date.clone(),
            original_year: raw.original_year,
            original_release_date: raw.original_release_date.clone(),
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

    pub fn effective_release_date(&self) -> Option<String> {
        self.release_date
            .as_deref()
            .and_then(normalize_iso_date)
            .or_else(|| self.year.map(|y| format!("{y:04}")))
    }

    pub fn effective_original_release_date(&self) -> Option<String> {
        self.original_release_date
            .as_deref()
            .and_then(normalize_iso_date)
            .or_else(|| self.original_year.map(|y| format!("{y:04}")))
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
        if before.year != after.year {
            diffs.push(TagFieldDiff {
                field: "year".to_string(),
                before: before.year.map(|v| v.to_string()),
                after: after.year.map(|v| v.to_string()),
            });
        } else {
            let before_date = before.effective_release_date();
            let after_date = after.effective_release_date();
            if before_date != after_date {
                diffs.push(TagFieldDiff {
                    field: "release_date".to_string(),
                    before: before_date,
                    after: after_date,
                });
            }
        }
        if before.original_year != after.original_year {
            diffs.push(TagFieldDiff {
                field: "original_year".to_string(),
                before: before.original_year.map(|v| v.to_string()),
                after: after.original_year.map(|v| v.to_string()),
            });
        } else {
            let before_orig = before.effective_original_release_date();
            let after_orig = after.effective_original_release_date();
            if before_orig != after_orig {
                diffs.push(TagFieldDiff {
                    field: "original_release_date".to_string(),
                    before: before_orig,
                    after: after_orig,
                });
            }
        }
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

/// Resolves a catalog track's `COMPOSER` values and optional distinct `ORIGINAL_COMPOSER`.
///
/// `ORIGINAL_COMPOSER` is emitted only when the work's original composer(s) genuinely differ
/// from the track's `COMPOSER` credit(s) (an arrangement override). On straight recordings where
/// `COMPOSER` already carries every work composer, `ORIGINAL_COMPOSER` is omitted so co-composers
/// are never hidden.
pub fn catalog_composers(track: &CatalogTrack) -> (Vec<String>, Option<String>) {
    let mut composers: Vec<String> = track
        .credits
        .iter()
        .filter(|c| c.role == CreditRole::Composer)
        .map(|c| match &c.instrument {
            Some(inst) => format!("{} ({inst})", c.name),
            None => c.name.clone(),
        })
        .collect();

    if composers.is_empty() {
        if let Some(wc) = track
            .work_composer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            composers = wc
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        return (composers, None);
    }

    let composer_keys: HashSet<String> = composers
        .iter()
        .flat_map(|c| extract_role_people(std::slice::from_ref(c)))
        .map(|(name, _)| name_key(&name))
        .collect();

    let mut original_candidates: Vec<String> = track
        .credits
        .iter()
        .filter(|c| c.role == CreditRole::OriginalComposer)
        .map(|c| c.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if original_candidates.is_empty()
        && let Some(wc) = track
            .work_composer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        original_candidates.push(wc.to_string());
    }

    let original = if original_candidates.is_empty() {
        None
    } else {
        let joined = original_candidates.join("; ");
        let work_people = extract_role_people(std::slice::from_ref(&joined));
        let has_distinct = work_people
            .iter()
            .any(|(name, _)| !composer_keys.contains(&name_key(name)));
        has_distinct.then_some(joined)
    };

    (composers, original)
}

/// Writes only the tag fields that changed between `before` and `after`, preserving
/// embedded cover art and all untouched frames (including custom Vorbis comments).
pub fn write_tag_snapshot(
    path: &Path,
    before: &TagSnapshot,
    after: &TagSnapshot,
) -> Result<(), TagError> {
    if TagSnapshot::diff(before, after).is_empty() {
        return Ok(());
    }

    let original_composer_edit = (before.original_composer != after.original_composer)
        .then_some(after.original_composer.as_deref());

    update_tags_once(
        path,
        |tag| {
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
            let before_date = before.effective_release_date();
            let after_date = after.effective_release_date();
            if before_date != after_date {
                tag.remove_key(ItemKey::Year);
                tag.remove_key(ItemKey::ReleaseDate);
                set_or_remove_text(tag, ItemKey::RecordingDate, after_date.as_deref());
            }
            let before_orig = before.effective_original_release_date();
            let after_orig = after.effective_original_release_date();
            if before_orig != after_orig {
                set_or_remove_text(tag, ItemKey::OriginalReleaseDate, after_orig.as_deref());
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
        },
        original_composer_edit,
    )
}

/// Writes full MusicBrainz-aligned catalog metadata (tags, works, credits, MBIDs, AcoustID)
/// and optionally embeds front cover art into `path` in a single file save.
pub fn write_catalog_tags(
    path: &Path,
    release: &CatalogRelease,
    track: &CatalogTrack,
    acoustid_id: Option<&str>,
    cover: Option<&CoverArt>,
    embed_art: bool,
) -> Result<(), TagError> {
    let (composers, distinct_orig_composer) = catalog_composers(track);
    let original_composer_edit = (!composers.is_empty() || distinct_orig_composer.is_some())
        .then_some(distinct_orig_composer.as_deref());

    update_tags_once(
        path,
        |tag| {
            tag.set_title(track.title.clone());
            write_artist_tags(
                tag,
                ItemKey::TrackArtist,
                ItemKey::TrackArtists,
                &track.artist,
                &track.artists,
            );
            write_artist_tags(
                tag,
                ItemKey::AlbumArtist,
                ItemKey::AlbumArtists,
                &release.album_artist,
                &release.album_artists,
            );

            tag.set_album(release.title.clone());
            tag.set_track(track.track_number);
            tag.set_track_total(track.track_total);
            tag.set_disk(track.disc_number);
            tag.set_disk_total(track.disc_total);

            if let Some(date) = release.effective_release_date() {
                tag.remove_key(ItemKey::Year);
                tag.remove_key(ItemKey::ReleaseDate);
                set_or_remove_text(tag, ItemKey::RecordingDate, Some(&date));
            }
            if let Some(orig_date) = release.effective_original_release_date() {
                set_or_remove_text(tag, ItemKey::OriginalReleaseDate, Some(&orig_date));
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
                let matching: Vec<String> = if role == CreditRole::Composer {
                    composers.clone()
                } else {
                    track
                        .credits
                        .iter()
                        .filter(|c| c.role == role)
                        .map(|c| match &c.instrument {
                            Some(inst) => format!("{} ({inst})", c.name),
                            None => c.name.clone(),
                        })
                        .collect()
                };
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
        },
        original_composer_edit,
    )
}

fn write_artist_tags(
    tag: &mut Tag,
    single_key: ItemKey,
    multi_key: ItemKey,
    written: &str,
    canonical_list: &[String],
) {
    set_or_remove_text(tag, single_key, Some(written));
    tag.remove_key(multi_key);
    let write_multi = canonical_list.len() > 1
        || (canonical_list.len() == 1 && needs_explicit_artist_tag(written, &canonical_list[0]));
    if write_multi {
        for a in canonical_list {
            let trimmed = a.trim();
            if !trimmed.is_empty() {
                tag.push(TagItem::new(
                    multi_key,
                    ItemValue::Text(trimmed.to_string()),
                ));
            }
        }
    }
}

/// Opens `path`, applies standard tag mutations (and optional Vorbis `ORIGINAL_COMPOSER` edit),
/// and saves to disk at most once while preserving custom Vorbis comments and untouched frames.
fn update_tags_once(
    path: &Path,
    edit_standard: impl FnOnce(&mut Tag),
    original_composer: Option<Option<&str>>,
) -> Result<(), TagError> {
    let read_opts = ParseOptions::new().read_properties(false);
    let mut probe = Probe::open(path)
        .map_err(|e| tag_err(path, e))?
        .options(read_opts);
    if probe.file_type().is_none() {
        probe = probe.guess_file_type().map_err(|e| tag_err(path, e))?;
    }

    match probe.file_type() {
        Some(ft @ (FileType::Flac | FileType::Vorbis | FileType::Opus | FileType::Speex)) => {
            let mut reader = probe.into_inner();
            let mut comments = match ft {
                FileType::Flac => {
                    let mut flac = lofty::flac::FlacFile::read_from(&mut reader, read_opts)
                        .map_err(|e| tag_err(path, e))?;
                    let mut vc = flac.remove_vorbis_comments().unwrap_or_default();
                    for (pic, info) in flac.remove_pictures() {
                        let _ = vc.insert_picture(pic, Some(info));
                    }
                    vc
                }
                FileType::Vorbis => {
                    let mut vorbis = lofty::ogg::VorbisFile::read_from(&mut reader, read_opts)
                        .map_err(|e| tag_err(path, e))?;
                    std::mem::take(vorbis.vorbis_comments_mut())
                }
                FileType::Opus => {
                    let mut opus = lofty::ogg::OpusFile::read_from(&mut reader, read_opts)
                        .map_err(|e| tag_err(path, e))?;
                    std::mem::take(opus.vorbis_comments_mut())
                }
                FileType::Speex => {
                    let mut speex = lofty::ogg::SpeexFile::read_from(&mut reader, read_opts)
                        .map_err(|e| tag_err(path, e))?;
                    std::mem::take(speex.vorbis_comments_mut())
                }
                _ => unreachable!(),
            };
            drop(reader);

            let (remainder, mut tag) = comments.split_tag();
            edit_standard(&mut tag);

            let mut final_pics = Vec::new();
            while !tag.pictures().is_empty() {
                final_pics.push(tag.remove_picture(0));
            }
            comments = remainder.merge_tag(tag);
            for pic in final_pics {
                let info = PictureInformation::from_picture(&pic).unwrap_or_default();
                let _ = comments.insert_picture(pic, Some(info));
            }

            if let Some(opt_val) = original_composer {
                comments.remove("ORIGINAL_COMPOSER").for_each(drop);
                if let Some(val) = opt_val.map(str::trim).filter(|v| !v.is_empty()) {
                    comments.insert("ORIGINAL_COMPOSER".to_string(), val.to_string());
                }
            }

            comments
                .save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))
        }
        _ => {
            let mut tagged = probe.read().map_err(|e| tag_err(path, e))?;
            if tagged.primary_tag().is_none() {
                tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
            }
            let tag = tagged
                .primary_tag_mut()
                .ok_or_else(|| tag_msg(path, "file format does not support writable tags"))?;
            edit_standard(tag);
            tagged
                .save_to_path(path, WriteOptions::default())
                .map_err(|e| tag_err(path, e))
        }
    }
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

    fn base_catalog_release(
        album_artist: &str,
        album_artists: Vec<&str>,
        mb_album_artist_ids: Vec<&str>,
        release_date: Option<&str>,
        original_release_date: Option<&str>,
        track: CatalogTrack,
    ) -> CatalogRelease {
        CatalogRelease {
            mb_release_id: "mb-rel-1".to_string(),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            title: "Test Album".to_string(),
            album_artist: album_artist.to_string(),
            album_artists: album_artists.into_iter().map(str::to_string).collect(),
            mb_album_artist_ids: mb_album_artist_ids
                .into_iter()
                .map(str::to_string)
                .collect(),
            year: release_date.and_then(parse_year_prefix),
            release_date: release_date.map(str::to_string),
            original_year: original_release_date.and_then(parse_year_prefix),
            original_release_date: original_release_date.map(str::to_string),
            label: Some("Test Label".to_string()),
            catalog_number: Some("TL-01".to_string()),
            country: Some("XW".to_string()),
            idiom_hint: None,
            tracks: vec![track],
            source: crate::model::ProvenanceSource::MusicBrainz,
        }
    }

    fn base_catalog_track(
        artist: &str,
        artists: Vec<&str>,
        mb_artist_ids: Vec<&str>,
    ) -> CatalogTrack {
        CatalogTrack {
            disc_number: 1,
            disc_total: 1,
            track_number: 1,
            track_total: 1,
            title: "Track One".to_string(),
            artist: artist.to_string(),
            artists: artists.into_iter().map(str::to_string).collect(),
            mb_artist_ids: mb_artist_ids.into_iter().map(str::to_string).collect(),
            length_ms: Some(1000),
            mb_recording_id: Some("mb-rec-1".to_string()),
            mb_track_id: Some("mb-trk-1".to_string()),
            work: None,
            mb_work_id: None,
            work_composer: None,
            isrc: None,
            credits: Vec::new(),
        }
    }

    fn read_raw_flac_comments(path: &Path) -> VorbisComments {
        let mut f = File::open(path).unwrap();
        lofty::flac::FlacFile::read_from(&mut f, ParseOptions::new().read_properties(false))
            .unwrap()
            .vorbis_comments()
            .unwrap()
            .clone()
    }

    #[test]
    fn straight_recording_omits_original_composer_and_preserves_co_composers() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Joint.flac");
        write_minimal_flac(&file);

        // Seed a stale ORIGINAL_COMPOSER (from pre-M0A Clio) and a custom Vorbis comment
        // to verify stale ORIGINAL_COMPOSER is actively cleared while custom comments survive.
        let mut seed = VorbisComments::new();
        seed.insert("ORIGINAL_COMPOSER".to_string(), "John Lennon".to_string());
        seed.insert("CUSTOM_MARKER".to_string(), "keep-me".to_string());
        seed.save_to_path(&file, WriteOptions::default()).unwrap();

        let mut track = base_catalog_track("The Beatles", vec!["The Beatles"], vec!["mb-beatles"]);
        track.work = Some("A Day in the Life".to_string());
        track.work_composer = Some("John Lennon; Paul McCartney".to_string());
        track.credits = vec![
            Credit {
                name: "John Lennon".to_string(),
                role: CreditRole::Composer,
                instrument: None,
                mb_artist_id: Some("mb-lennon".to_string()),
            },
            Credit {
                name: "Paul McCartney".to_string(),
                role: CreditRole::Composer,
                instrument: None,
                mb_artist_id: Some("mb-mccartney".to_string()),
            },
        ];
        let release = base_catalog_release(
            "The Beatles",
            vec!["The Beatles"],
            vec!["mb-beatles"],
            Some("1967-05-26"),
            Some("1967-05-26"),
            track.clone(),
        );

        write_catalog_tags(&file, &release, &track, None, None, false).unwrap();

        let vc = read_raw_flac_comments(&file);
        let composers: Vec<&str> = vc.get_all("COMPOSER").collect();
        assert_eq!(composers, vec!["John Lennon", "Paul McCartney"]);
        assert_eq!(
            vc.get("ORIGINAL_COMPOSER"),
            None,
            "straight recordings must not write ORIGINAL_COMPOSER"
        );
        assert_eq!(vc.get("CUSTOM_MARKER"), Some("keep-me"));

        let raw = read_tags(&file).unwrap();
        assert_eq!(raw.original_composer, None);
        let credits = build_credits(&raw);
        let scanned_composers: Vec<&str> = credits
            .iter()
            .filter(|c| c.role == CreditRole::Composer)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(scanned_composers, vec!["John Lennon", "Paul McCartney"]);

        let scanned =
            into_scanned_track("01 Joint.flac".to_string(), 0, 0, String::new(), None, raw);
        assert_eq!(
            scanned.work_composer.as_deref(),
            Some("John Lennon; Paul McCartney")
        );
    }

    #[test]
    fn arrangement_writes_distinct_original_composer_and_survives_other_edits() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Brandenburg.flac");
        write_minimal_flac(&file);

        let mut seed = VorbisComments::new();
        seed.insert("REPLAYGAIN_TRACK_GAIN".to_string(), "-6.50 dB".to_string());
        seed.insert("DISCOGS_RELEASE_ID".to_string(), "123456".to_string());
        seed.insert("CUSTOM_MARKER".to_string(), "keep-me".to_string());
        seed.save_to_path(&file, WriteOptions::default()).unwrap();

        let mut track = base_catalog_track("Wendy Carlos", vec!["Wendy Carlos"], vec!["mb-wc"]);
        track.work = Some("Brandenburg Concerto No. 3".to_string());
        track.work_composer = Some("Johann Sebastian Bach".to_string());
        track.credits = vec![Credit {
            name: "Wendy Carlos".to_string(),
            role: CreditRole::Composer,
            instrument: None,
            mb_artist_id: Some("mb-wc".to_string()),
        }];
        let release = base_catalog_release(
            "Wendy Carlos",
            vec!["Wendy Carlos"],
            vec!["mb-wc"],
            Some("1968-10"),
            Some("1721"),
            track.clone(),
        );
        let cover = CoverArt {
            bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
            mime_type: "image/jpeg".to_string(),
        };

        write_catalog_tags(&file, &release, &track, None, Some(&cover), true).unwrap();

        let vc = read_raw_flac_comments(&file);
        assert_eq!(vc.get("COMPOSER"), Some("Wendy Carlos"));
        assert_eq!(vc.get("ORIGINAL_COMPOSER"), Some("Johann Sebastian Bach"));
        assert_eq!(vc.get("REPLAYGAIN_TRACK_GAIN"), Some("-6.50 dB"));
        assert_eq!(vc.get("DISCOGS_RELEASE_ID"), Some("123456"));
        assert_eq!(vc.get("CUSTOM_MARKER"), Some("keep-me"));
        assert!(
            crate::ops::has_front_cover(&file).unwrap(),
            "embedded front cover must be written during single-pass save"
        );

        let raw = read_tags(&file).unwrap();
        assert_eq!(
            raw.original_composer.as_deref(),
            Some("Johann Sebastian Bach")
        );
        let credits = build_credits(&raw);
        assert!(
            credits
                .iter()
                .any(|c| c.role == CreditRole::Composer && c.name == "Wendy Carlos")
        );
        assert!(
            credits.iter().any(
                |c| c.role == CreditRole::OriginalComposer && c.name == "Johann Sebastian Bach"
            )
        );

        // Editing an unrelated field via write_tag_snapshot must keep ORIGINAL_COMPOSER,
        // mapped & unmapped Vorbis comments, and embedded front cover intact.
        let before = TagSnapshot::from_raw(&raw);
        let patch = TagPatch {
            genre: FieldEdit::Set("Electronic".to_string()),
            ..Default::default()
        };
        let after = patch.apply_to(&before);
        write_tag_snapshot(&file, &before, &after).unwrap();

        let vc_after = read_raw_flac_comments(&file);
        assert_eq!(
            vc_after.get("ORIGINAL_COMPOSER"),
            Some("Johann Sebastian Bach")
        );
        assert_eq!(vc_after.get("REPLAYGAIN_TRACK_GAIN"), Some("-6.50 dB"));
        assert_eq!(vc_after.get("DISCOGS_RELEASE_ID"), Some("123456"));
        assert_eq!(vc_after.get("CUSTOM_MARKER"), Some("keep-me"));
        assert_eq!(vc_after.get("GENRE"), Some("Electronic"));
        assert!(
            crate::ops::has_front_cover(&file).unwrap(),
            "embedded front cover must survive write_tag_snapshot"
        );
    }

    #[test]
    fn full_iso_dates_round_trip_on_write_scan_and_undo() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("01 Date.flac");
        write_minimal_flac(&file);

        let track = base_catalog_track("Justin E. Bell", vec!["Justin E. Bell"], vec!["a1"]);
        let release = base_catalog_release(
            "Justin E. Bell",
            vec!["Justin E. Bell"],
            vec!["a1"],
            Some("2016-11-10"),
            Some("2015-08"),
            track.clone(),
        );
        write_catalog_tags(&file, &release, &track, None, None, false).unwrap();

        let vc = read_raw_flac_comments(&file);
        assert_eq!(vc.get("DATE"), Some("2016-11-10"));
        assert_eq!(vc.get("ORIGINALDATE"), Some("2015-08"));

        let raw = read_tags(&file).unwrap();
        assert_eq!(raw.year, Some(2016));
        assert_eq!(raw.release_date.as_deref(), Some("2016-11-10"));
        assert_eq!(raw.original_year, Some(2015));
        assert_eq!(raw.original_release_date.as_deref(), Some("2015-08"));

        let scanned = into_scanned_track(
            "01 Date.flac".to_string(),
            0,
            0,
            String::new(),
            None,
            raw.clone(),
        );
        assert_eq!(scanned.release_date.as_deref(), Some("2016-11-10"));
        assert_eq!(scanned.original_release_date.as_deref(), Some("2015-08"));

        // Retagging year and undoing must restore the full ISO date verbatim.
        let before = TagSnapshot::from_raw(&raw);
        let after = TagPatch {
            year: FieldEdit::Set(2020),
            ..Default::default()
        }
        .apply_to(&before);
        write_tag_snapshot(&file, &before, &after).unwrap();
        let updated = read_tags(&file).unwrap();
        assert_eq!(updated.year, Some(2020));
        assert_eq!(updated.release_date.as_deref(), Some("2020"));

        write_tag_snapshot(&file, &after, &before).unwrap();
        let reverted = read_tags(&file).unwrap();
        assert_eq!(reverted.year, Some(2016));
        assert_eq!(reverted.release_date.as_deref(), Some("2016-11-10"));

        // Reading fallback RELEASEDATE and timestamp format works cleanly too.
        let fallback_file = dir.path().join("02 ReleaseDate.flac");
        write_minimal_flac(&fallback_file);
        let mut vc2 = VorbisComments::new();
        vc2.insert("TITLE".to_string(), "Fallback".to_string());
        vc2.insert(
            "RELEASEDATE".to_string(),
            "1999-04-02T00:00:00Z".to_string(),
        );
        vc2.save_to_path(&fallback_file, WriteOptions::default())
            .unwrap();
        let raw2 = read_tags(&fallback_file).unwrap();
        assert_eq!(raw2.year, Some(1999));
        assert_eq!(raw2.release_date.as_deref(), Some("1999-04-02"));

        // Verify ID3v2 (TDRC/TDOR) and MP4 Ilst (©day/ORIGINALDATE) preserve full ISO dates too.
        let mut id3_tag = Tag::new(TagType::Id3v2);
        id3_tag.insert_text(ItemKey::RecordingDate, "2016-11-10".to_string());
        id3_tag.insert_text(ItemKey::OriginalReleaseDate, "1981-09".to_string());
        let id3_native: lofty::id3::v2::Id3v2Tag = id3_tag.into();
        let id3_back: Tag = id3_native.into();
        assert_eq!(
            id3_back.get_string(ItemKey::RecordingDate),
            Some("2016-11-10")
        );
        assert_eq!(
            id3_back.get_string(ItemKey::OriginalReleaseDate),
            Some("1981-09")
        );

        let mut mp4_tag = Tag::new(TagType::Mp4Ilst);
        mp4_tag.insert_text(ItemKey::RecordingDate, "2016-11-10".to_string());
        mp4_tag.insert_text(ItemKey::OriginalReleaseDate, "1981-09".to_string());
        let mp4_native: lofty::mp4::Ilst = mp4_tag.into();
        let mp4_back: Tag = mp4_native.into();
        assert_eq!(
            mp4_back.get_string(ItemKey::RecordingDate),
            Some("2016-11-10")
        );
        assert_eq!(
            mp4_back.get_string(ItemKey::OriginalReleaseDate),
            Some("1981-09")
        );
    }

    #[test]
    fn ambiguous_single_artist_writes_explicit_artists_and_round_trips_verbatim() {
        let dir = TempDir::new().unwrap();
        let cases = [
            "Simon & Garfunkel",
            "Earth, Wind & Fire",
            "Crosby, Stills & Nash",
            "Nick Cave & The Bad Seeds",
        ];

        for (idx, band) in cases.iter().enumerate() {
            let file = dir.path().join(format!("{idx:02}.flac"));
            write_minimal_flac(&file);
            let mbid = format!("mb-artist-{idx}");
            let track = base_catalog_track(band, vec![band], vec![&mbid]);
            let release = base_catalog_release(
                band,
                vec![band],
                vec![&mbid],
                Some("1970-01-26"),
                Some("1970-01-26"),
                track.clone(),
            );
            write_catalog_tags(&file, &release, &track, None, None, false).unwrap();

            let vc = read_raw_flac_comments(&file);
            assert_eq!(
                vc.get_all("ARTISTS").collect::<Vec<_>>(),
                vec![*band],
                "{band}: explicit ARTISTS tag must be written"
            );
            assert_eq!(
                vc.get_all("ALBUMARTISTS").collect::<Vec<_>>(),
                vec![*band],
                "{band}: explicit ALBUMARTISTS tag must be written"
            );

            let raw = read_tags(&file).unwrap();
            assert_eq!(raw.artists, vec![(*band).to_string()]);
            assert_eq!(raw.album_artists, vec![(*band).to_string()]);

            let credits = build_credits(&raw);
            let artist_credits: Vec<&Credit> = credits
                .iter()
                .filter(|c| c.role == CreditRole::Artist)
                .collect();
            assert_eq!(artist_credits.len(), 1, "{band} must not be split");
            assert_eq!(artist_credits[0].name, *band);
            assert_eq!(
                artist_credits[0].mb_artist_id.as_deref(),
                Some(mbid.as_str())
            );

            let album_artist_credits: Vec<&Credit> = credits
                .iter()
                .filter(|c| c.role == CreditRole::AlbumArtist)
                .collect();
            assert_eq!(album_artist_credits.len(), 1, "{band} must not be split");
            assert_eq!(album_artist_credits[0].name, *band);
            assert_eq!(
                album_artist_credits[0].mb_artist_id.as_deref(),
                Some(mbid.as_str())
            );
        }

        // Multi-artist track & release round-trip both artists and MBIDs cleanly.
        let collab = dir.path().join("collab.flac");
        write_minimal_flac(&collab);
        let track = base_catalog_track(
            "Miles Davis & John Coltrane",
            vec!["Miles Davis", "John Coltrane"],
            vec!["mb-miles", "mb-coltrane"],
        );
        let release = base_catalog_release(
            "Miles Davis & John Coltrane",
            vec!["Miles Davis", "John Coltrane"],
            vec!["mb-miles", "mb-coltrane"],
            Some("1959-08-17"),
            Some("1959-08-17"),
            track.clone(),
        );
        write_catalog_tags(&collab, &release, &track, None, None, false).unwrap();
        let vc_collab = read_raw_flac_comments(&collab);
        assert_eq!(
            vc_collab.get_all("ARTISTS").collect::<Vec<_>>(),
            vec!["Miles Davis", "John Coltrane"]
        );
        assert_eq!(
            vc_collab.get_all("ALBUMARTISTS").collect::<Vec<_>>(),
            vec!["Miles Davis", "John Coltrane"]
        );
        let raw_collab = read_tags(&collab).unwrap();
        let collab_credits = build_credits(&raw_collab);
        let track_artists: Vec<(&str, Option<&str>)> = collab_credits
            .iter()
            .filter(|c| c.role == CreditRole::Artist)
            .map(|c| (c.name.as_str(), c.mb_artist_id.as_deref()))
            .collect();
        assert_eq!(
            track_artists,
            vec![
                ("Miles Davis", Some("mb-miles")),
                ("John Coltrane", Some("mb-coltrane")),
            ]
        );
        let album_artists: Vec<(&str, Option<&str>)> = collab_credits
            .iter()
            .filter(|c| c.role == CreditRole::AlbumArtist)
            .map(|c| (c.name.as_str(), c.mb_artist_id.as_deref()))
            .collect();
        assert_eq!(
            album_artists,
            vec![
                ("Miles Davis", Some("mb-miles")),
                ("John Coltrane", Some("mb-coltrane")),
            ]
        );

        // Plain single artist needs no redundant ARTISTS / ALBUMARTISTS tags.
        let plain = dir.path().join("plain.flac");
        write_minimal_flac(&plain);
        let track = base_catalog_track("Justin E. Bell", vec!["Justin E. Bell"], vec!["a1"]);
        let release = base_catalog_release(
            "Justin E. Bell",
            vec!["Justin E. Bell"],
            vec!["a1"],
            Some("2016"),
            Some("2016"),
            track.clone(),
        );
        write_catalog_tags(&plain, &release, &track, None, None, false).unwrap();
        let vc = read_raw_flac_comments(&plain);
        assert_eq!(vc.get("ARTISTS"), None);
        assert_eq!(vc.get("ALBUMARTISTS"), None);
    }
}
