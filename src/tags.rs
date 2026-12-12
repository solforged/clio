use crate::model::{
    AudioFormat, Credit, CreditRole, Idiom, extract_people, extract_role_people, fold_search_text,
};
use crate::store::ScannedTrack;
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::prelude::{Accessor, ItemKey};
use lofty::probe::Probe;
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
    let written: Vec<&str> = tag
        .get_strings(single)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    *people = tag
        .get_strings(multiple)
        .map(str::trim)
        .filter(|s| !s.is_empty())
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

fn tag_err(path: &Path, err: impl ToString) -> TagError {
    TagError {
        path: path.display().to_string(),
        message: err.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::prelude::TagExt;
    use lofty::tag::{ItemValue, Tag, TagItem, TagType};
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
        bytes.extend_from_slice(&[0; 16]);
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
}
