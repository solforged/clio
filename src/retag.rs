//! Better tags for an album's files from a MusicBrainz release: which file
//! is which track of the release, what that would change in its tags, and
//! writing it.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use lofty::{
    config::WriteOptions,
    file::{AudioFile, TaggedFileExt},
    prelude::{Accessor, ItemKey},
    tag::{Tag, TagType, items::Timestamp},
};

use crate::{
    library::Track,
    musicbrainz::{Release, ReleaseTrack},
};

/// The least a file must fit a release track to be taken for it.
const ENOUGH: f64 = 0.7;

/// The difference in length from which two tracks are not alike at all.
const TOLERANCE_MS: f64 = 10_000.0;

/// The difference in length up to which two tracks are the same recording,
/// cut the same way.
const SAME_MS: u64 = 100;

/// The tags a release gives one of its tracks.
#[derive(Clone, Debug)]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    /// The year of the release; without one the file keeps its own.
    pub year: Option<u32>,
    pub track_no: u32,
    /// The disc, when the release has more than one; the file keeps its own
    /// otherwise.
    pub disc_no: Option<u32>,
    /// The ids of the release and of the recording at MusicBrainz.
    pub release_id: String,
    pub recording_id: String,
}

/// A file of an album, and the release track it was taken for.
#[derive(Clone, Debug)]
pub struct Match {
    pub track: Track,
    /// The tags of the release track the file fits, if it fits one.
    pub tags: Option<Tags>,
    /// How well it fits, 0–1.
    pub fit: f64,
}

/// A tag the release would change in a file.
#[derive(Debug)]
pub struct Change {
    pub tag: &'static str,
    pub from: String,
    pub to: String,
}

/// What a write did.
#[derive(Debug, Default)]
pub struct Written {
    /// Files whose tags were written.
    pub files: usize,
    /// Files that could not be written, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

impl Match {
    /// The tags the release would change in the file.
    pub fn changes(&self) -> Vec<Change> {
        let Some(tags) = &self.tags else {
            return Vec::new();
        };
        let track = &self.track;
        let number = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
        let mut changes = vec![
            ("Title", track.title.clone(), tags.title.clone()),
            ("Artist", track.artist.clone(), tags.artist.clone()),
            ("Album", track.album.clone(), tags.album.clone()),
            (
                "Album artist",
                track.album_artist.clone(),
                tags.album_artist.clone(),
            ),
            ("Track", number(track.track_no), tags.track_no.to_string()),
        ];
        if tags.disc_no.is_some() {
            changes.push(("Disc", number(track.disc_no), number(tags.disc_no)));
        }
        if tags.year.is_some() {
            changes.push(("Year", number(track.year), number(tags.year)));
        }
        changes
            .into_iter()
            .filter(|(_, from, to)| from != to)
            .map(|(tag, from, to)| Change { tag, from, to })
            .collect()
    }
}

/// Takes each of `tracks`, the files of an album, for the track of
/// `release` it fits best, and what is left for the track of its very
/// length. Within a folder no two files are the same track; a second copy
/// of the album in another folder is matched on its own.
pub fn compare(tracks: Vec<Track>, release: &Release) -> Vec<Match> {
    let mut found: Vec<Option<(usize, f64)>> = vec![None; tracks.len()];
    {
        let mut folders: HashMap<Option<&Path>, Vec<usize>> = HashMap::new();
        for (file, track) in tracks.iter().enumerate() {
            let folder = Path::new(&track.path).parent();
            folders.entry(folder).or_default().push(file);
        }
        for files in folders.values() {
            let mut pairs = Vec::new();
            for &file in files {
                for (of, track) in release.tracks.iter().enumerate() {
                    let fit = fit(&tracks[file], track);
                    if fit >= ENOUGH {
                        pairs.push((fit, file, of));
                    }
                }
            }
            // The best fits first: each takes its file and its track out of
            // the running.
            pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut taken = vec![false; release.tracks.len()];
            for (fit, file, of) in pairs {
                if found[file].is_none() && !taken[of] {
                    found[file] = Some((of, fit));
                    taken[of] = true;
                }
            }
            // What is left on both sides and has the very same length
            // belongs together too, whatever the titles say: one recording
            // under two names.
            for &file in files {
                if found[file].is_some() {
                    continue;
                }
                let mut same = release.tracks.iter().enumerate().filter(|(of, track)| {
                    let length = track.length_ms;
                    !taken[*of]
                        && length.is_some_and(|ms| ms.abs_diff(tracks[file].duration_ms) <= SAME_MS)
                });
                // Two such tracks would be a guess.
                if let (Some((of, track)), None) = (same.next(), same.next()) {
                    found[file] = Some((of, fit(&tracks[file], track)));
                    taken[of] = true;
                }
            }
        }
    }
    tracks
        .into_iter()
        .zip(found)
        .map(|(track, found)| match found {
            Some((of, fit)) => Match {
                track,
                tags: Some(tags(release, &release.tracks[of])),
                fit,
            },
            None => Match {
                track,
                tags: None,
                fit: 0.0,
            },
        })
        .collect()
}

/// How well a file fits a release track, 0–1: the mean of how alike their
/// titles and their lengths are, and halfway from there to 1 when the file
/// has the track's number.
fn fit(track: &Track, of: &ReleaseTrack) -> f64 {
    let title = alike(&track.title, &of.title);
    let length = match of.length_ms {
        Some(ms) => 1.0 - (ms.abs_diff(track.duration_ms) as f64 / TOLERANCE_MS).min(1.0),
        // MusicBrainz does not know: no evidence either way.
        None => 0.5,
    };
    let fit = f64::midpoint(title, length);
    let numbered =
        track.track_no == Some(of.number) && track.disc_no.is_none_or(|disc| disc == of.disc);
    if numbered {
        f64::midpoint(fit, 1.0)
    } else {
        fit
    }
}

/// How alike two titles are, 0–1: by the edits that turn the letters and
/// digits of one into those of the other, whatever their case.
fn alike(a: &str, b: &str) -> f64 {
    let letters = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let (a, b) = (letters(a), letters(b));
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 1.0;
    }
    1.0 - edits(&a, &b) as f64 / longest as f64
}

/// The fewest insertions, deletions and replacements of a character that
/// turn `a` into `b`: the Levenshtein distance, a row of its table at a
/// time.
fn edits(a: &[char], b: &[char]) -> usize {
    // row[j] is the distance between the part of `a` read so far and the
    // first j characters of `b`.
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y {
                diagonal
            } else {
                1 + diagonal.min(above).min(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The tags `release` gives its track `track`.
fn tags(release: &Release, track: &ReleaseTrack) -> Tags {
    Tags {
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: release.title.clone(),
        album_artist: release.artist.clone(),
        year: release.date.get(..4).and_then(|year| year.parse().ok()),
        track_no: track.number,
        disc_no: (release.discs > 1).then_some(track.disc),
        release_id: release.id.clone(),
        recording_id: track.recording.clone(),
    }
}

/// Writes the release's tags into every file that was taken for one of its
/// tracks.
pub fn write(matches: &[Match]) -> Written {
    let mut written = Written::default();
    for found in matches {
        let Some(tags) = &found.tags else {
            continue;
        };
        let path = Path::new(&found.track.path);
        match rewrite(path, tags, found.track.year) {
            Ok(()) => written.files += 1,
            Err(e) => written.failed.push((path.to_owned(), format!("{e:#}"))),
        }
    }
    written
}

/// Writes `tags` into the file at `path`, whose year is `year` now. The tags
/// go into a copy that then takes the file's place, so that a failure leaves
/// the file as it was.
fn rewrite(path: &Path, tags: &Tags, year: Option<u32>) -> Result<()> {
    let mut tagged = lofty::read_from_path(path)
        .with_context(|| format!("cannot read the tags of {}", path.display()))?;
    if tagged.tags().is_empty() {
        tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
    }
    // An MP3 often carries two tags, an old one and a newer one: both get
    // the values, as far as each can hold them.
    let kinds: Vec<TagType> = tagged.tags().iter().map(Tag::tag_type).collect();
    for kind in kinds {
        let tag = tagged
            .tag_mut(kind)
            .with_context(|| format!("{} takes no tag", path.display()))?;
        tag.set_title(tags.title.clone());
        tag.set_artist(tags.artist.clone());
        tag.set_album(tags.album.clone());
        tag.insert_text(ItemKey::AlbumArtist, tags.album_artist.clone());
        tag.set_track(tags.track_no);
        if let Some(disc) = tags.disc_no {
            tag.set_disk(disc);
        }
        // A date of the right year may say more than the year: it stays.
        if let Some(release) = tags.year.filter(|release| year != Some(*release)) {
            tag.set_date(Timestamp {
                year: u16::try_from(release)?,
                ..Timestamp::default()
            });
        }
        tag.insert_text(ItemKey::MusicBrainzReleaseId, tags.release_id.clone());
        tag.insert_text(ItemKey::MusicBrainzRecordingId, tags.recording_id.clone());
    }

    let mut copy = path.as_os_str().to_owned();
    copy.push(".clio");
    let copy = PathBuf::from(copy);
    let saved = fs::copy(path, &copy)
        .map_err(anyhow::Error::from)
        .and_then(|_| {
            let mut file = OpenOptions::new().read(true).write(true).open(&copy)?;
            tagged.save_to(&mut file, WriteOptions::default())?;
            Ok(fs::rename(&copy, path)?)
        });
    if saved.is_err() {
        let _ = fs::remove_file(&copy);
    }
    saved.with_context(|| format!("cannot write the tags of {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, title: &str, duration_ms: u64, track_no: Option<u32>) -> Track {
        Track {
            id: 0,
            path: path.to_owned(),
            title: title.to_owned(),
            artist: String::new(),
            album: String::new(),
            genre: String::new(),
            year: None,
            track_no,
            disc_no: None,
            duration_ms,
            format: String::new(),
            bitrate_kbps: None,
            sample_rate: None,
            favorite: false,
            remote_id: None,
            album_artist: String::new(),
            recording_id: None,
            copy_of: None,
        }
    }

    fn release(tracks: &[(&str, u64)]) -> Release {
        Release {
            id: "release".to_owned(),
            title: "Album".to_owned(),
            artist: "Artist".to_owned(),
            date: "2002-04-05".to_owned(),
            discs: 1,
            tracks: (1..)
                .zip(tracks)
                .map(|(number, (title, length_ms))| ReleaseTrack {
                    disc: 1,
                    number,
                    title: (*title).to_owned(),
                    artist: "Artist".to_owned(),
                    length_ms: Some(*length_ms),
                    recording: format!("recording {number}"),
                })
                .collect(),
        }
    }

    /// The track numbers the files were taken for.
    fn numbers(matches: &[Match]) -> Vec<Option<u32>> {
        matches
            .iter()
            .map(|found| found.tags.as_ref().map(|tags| tags.track_no))
            .collect()
    }

    #[test]
    fn edits_counts_insertions_deletions_and_replacements() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(edits(&chars("kitten"), &chars("sitting")), 3);
        assert_eq!(edits(&chars(""), &chars("abc")), 3);
        assert_eq!(edits(&chars("abc"), &chars("abc")), 0);
    }

    #[test]
    fn files_named_by_a_game_find_their_tracks_by_length() {
        // Two loops with near-identical names: only the lengths tell them
        // apart.
        let release = release(&[
            ("The Arctic Caverns 1", 45_351),
            ("The Arctic Caverns 2", 36_156),
            ("Glacern 1", 48_513),
        ]);
        let files = vec![
            file("/a/Arcticcaverns_02.mp3", "Arcticcaverns_02", 36_180, None),
            file("/a/Arcticcaverns_01.mp3", "Arcticcaverns_01", 45_375, None),
        ];
        let matches = compare(files, &release);
        assert_eq!(numbers(&matches), [Some(2), Some(1)]);
        assert_eq!(matches[1].tags.as_ref().unwrap().year, Some(2002));
    }

    #[test]
    fn a_file_under_another_name_is_found_by_its_very_length() {
        let release = release(&[("The Menu", 61_642), ("Glacern 1", 48_513)]);
        let files = vec![
            file("/a/Frontend.mp3", "Frontend", 61_649, None),
            file("/a/Glacern_01.mp3", "Glacern_01", 48_520, None),
            // Nothing of the release is like it or as long.
            file("/a/Credits.mp3", "Credits", 200_000, None),
        ];
        assert_eq!(numbers(&compare(files, &release)), [Some(1), Some(2), None]);
    }

    #[test]
    fn a_file_the_release_lacks_is_left_alone() {
        let release = release(&[("Intro", 60_000), ("Theme", 120_000)]);
        let files = vec![
            file("/a/1.mp3", "Intro", 60_000, Some(1)),
            // As long as the theme, but another piece.
            file("/a/9.mp3", "Bonus Interview", 120_400, Some(9)),
        ];
        assert_eq!(numbers(&compare(files, &release)), [Some(1), None]);
    }

    #[test]
    fn two_copies_of_an_album_are_both_matched() {
        let release = release(&[("Intro", 60_000), ("Theme", 120_000)]);
        let files = vec![
            file("/a/Intro.mp3", "Intro", 60_000, None),
            file("/b/Intro.mp3", "Intro", 60_000, None),
            file("/a/Theme.mp3", "Theme", 120_000, None),
            // In one folder a track is taken once: this is no second intro.
            file("/a/Intro again.mp3", "Intro", 60_000, None),
        ];
        assert_eq!(
            numbers(&compare(files, &release)),
            [Some(1), Some(1), Some(2), None]
        );
    }
}
