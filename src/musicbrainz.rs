//! MusicBrainz, the open music encyclopedia, as the source of better tags:
//! the releases an album may be, and the tracks of one of them.

use std::{
    cmp::Reverse,
    sync::{Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, de::DeserializeOwned};

/// The root of the web service.
const ROOT: &str = "https://musicbrainz.org/ws/2";

/// Who is asking. MusicBrainz slows down clients that do not say.
const USER_AGENT: &str = concat!("clio/", env!("CARGO_PKG_VERSION"));

/// MusicBrainz takes one request a second from a client.
const PACE: Duration = Duration::from_secs(1);

/// How often a request is sent while the server answers that it is busy.
const TRIES: u32 = 4;

/// How long the server may take over one request.
const ANSWER: Duration = Duration::from_secs(30);

/// How many releases a search asks for.
const CANDIDATES: usize = 8;

/// A client of the web service.
pub struct MusicBrainz {
    agent: ureq::Agent,
    /// When the last request was sent.
    last: Mutex<Option<Instant>>,
}

/// A release an album may be, as a search describes it.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// The release's id at MusicBrainz.
    pub id: String,
    pub title: String,
    pub artist: String,
    /// `2002-04-05`, `2002`, or empty when MusicBrainz has no date.
    pub date: String,
    /// The country code of the release, or empty.
    pub country: String,
    /// `Official`, `Bootleg`, or empty.
    pub status: String,
    /// How many tracks all its discs have.
    pub tracks: usize,
}

/// A release with its tracks.
#[derive(Clone, Debug)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub artist: String,
    /// When the album first came out, in this release or an earlier one:
    /// `2002-04-05`, `2002`, or empty.
    pub date: String,
    /// How many discs it has.
    pub discs: usize,
    pub tracks: Vec<ReleaseTrack>,
}

/// A track of a release.
#[derive(Clone, Debug)]
pub struct ReleaseTrack {
    /// The disc it is on, from 1.
    pub disc: u32,
    /// Its place on the disc, from 1.
    pub number: u32,
    pub title: String,
    pub artist: String,
    pub length_ms: Option<u64>,
    /// The id of its recording at MusicBrainz.
    pub recording: String,
}

/// The answer to a search for releases.
#[derive(Deserialize)]
struct Found {
    releases: Vec<FoundRelease>,
}

/// A release in a search's answer.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct FoundRelease {
    id: String,
    /// How well it fits the search, 0–100.
    score: u8,
    title: String,
    artist_credit: Option<Vec<Credit>>,
    date: Option<String>,
    country: Option<String>,
    status: Option<String>,
    track_count: Option<usize>,
}

/// One name of an artist credit, and what joins it to the next.
#[derive(Deserialize)]
struct Credit {
    name: String,
    joinphrase: Option<String>,
}

/// A release as a lookup returns it.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Lookup {
    id: String,
    title: String,
    artist_credit: Option<Vec<Credit>>,
    date: Option<String>,
    release_group: Option<ReleaseGroup>,
    media: Vec<Medium>,
}

/// The album a release is one edition of.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseGroup {
    first_release_date: Option<String>,
}

/// A disc of a release.
#[derive(Deserialize)]
struct Medium {
    position: u32,
    tracks: Option<Vec<LookupTrack>>,
}

/// A track of a disc.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LookupTrack {
    position: u32,
    title: String,
    /// In milliseconds.
    length: Option<u64>,
    artist_credit: Option<Vec<Credit>>,
    recording: Recording,
}

/// The recording a track plays.
#[derive(Deserialize)]
struct Recording {
    id: String,
}

impl MusicBrainz {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(USER_AGENT)
            .timeout_global(Some(ANSWER))
            .build();
        Self {
            agent: config.into(),
            last: Mutex::new(None),
        }
    }

    /// The server's JSON answer to a GET of `path` with `query`, asked
    /// again while the server is busy.
    fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let url = format!("{ROOT}/{path}");
        let mut tries = 0;
        loop {
            self.pace();
            tries += 1;
            let answer = self
                .agent
                .get(&url)
                .query("fmt", "json")
                .query_pairs(query.iter().copied())
                .call();
            match answer {
                // The server sheds load with this status, and takes the
                // request a little later.
                Err(ureq::Error::StatusCode(503)) if tries < TRIES => thread::sleep(PACE * tries),
                answer => {
                    return answer
                        .and_then(|mut answer| answer.body_mut().read_json())
                        .with_context(|| format!("GET {url}"));
                }
            }
        }
    }

    /// Waits until a second has passed since the last request of any
    /// thread.
    fn pace(&self) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(wait) = last.and_then(|last| PACE.checked_sub(last.elapsed())) {
            thread::sleep(wait);
        }
        *last = Some(Instant::now());
    }

    /// The releases MusicBrainz finds for the album `album` by `artist`,
    /// best first: by how well they fit the search, then by how close they
    /// come to `files` tracks.
    pub fn search(&self, album: &str, artist: &str, files: usize) -> Result<Vec<Candidate>> {
        // The search reads punctuation as its own syntax, so words only. A
        // compilation's artist is no name to search for.
        let artist = if artist.eq_ignore_ascii_case("Various Artists") {
            ""
        } else {
            artist
        };
        let words: String = format!("{album} {artist}")
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let limit = CANDIDATES.to_string();
        let mut found: Found = self.get("release", &[("query", &words), ("limit", &limit)])?;
        found
            .releases
            .sort_by_key(|r| (Reverse(r.score), r.track_count.unwrap_or(0).abs_diff(files)));
        Ok(found
            .releases
            .into_iter()
            .map(|release| Candidate {
                id: release.id,
                title: release.title,
                artist: credit(release.artist_credit),
                date: release.date.unwrap_or_default(),
                country: release.country.unwrap_or_default(),
                status: release.status.unwrap_or_default(),
                tracks: release.track_count.unwrap_or(0),
            })
            .collect())
    }

    /// The release with the id `id`, with its tracks.
    pub fn release(&self, id: &str) -> Result<Release> {
        let lookup: Lookup = self.get(
            &format!("release/{id}"),
            &[("inc", "recordings+artist-credits+release-groups")],
        )?;
        let discs = lookup.media.len();
        let mut tracks = Vec::new();
        for medium in lookup.media {
            for track in medium.tracks.unwrap_or_default() {
                tracks.push(ReleaseTrack {
                    disc: medium.position,
                    number: track.position,
                    title: track.title,
                    artist: credit(track.artist_credit),
                    length_ms: track.length,
                    recording: track.recording.id,
                });
            }
        }
        // A reissue is dated years after the album.
        let first = lookup
            .release_group
            .and_then(|group| group.first_release_date)
            .filter(|date| !date.is_empty());
        Ok(Release {
            id: lookup.id,
            title: lookup.title,
            artist: credit(lookup.artist_credit),
            date: first.or(lookup.date).unwrap_or_default(),
            discs,
            tracks,
        })
    }
}

/// An artist credit in one line: its names with what joins them.
fn credit(credit: Option<Vec<Credit>>) -> String {
    let mut line = String::new();
    for part in credit.unwrap_or_default() {
        line.push_str(&part.name);
        line.push_str(part.joinphrase.as_deref().unwrap_or_default());
    }
    line
}
