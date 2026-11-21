//! A Jellyfin server as a source of tracks. A scan lists the server's audio
//! items into the library, the player downloads them from the URLs the
//! library keeps, and favorites are marked on the server.
//!
//! The API key is not stored. The settings keep a command that prints it,
//! run the first time a request needs it: listings and favorites do, the
//! audio itself does not.

use std::{
    collections::HashSet,
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    library::{Library, Scanned},
    scan::{Progress, Summary},
};

/// The setting holding the connected server.
const SETTING: &str = "jellyfin";

/// Items per request of a listing.
const PAGE: usize = 500;

/// How long the server may take over one request.
const ANSWER: Duration = Duration::from_secs(30);

/// A connected server, as the settings keep it.
#[derive(Deserialize, Serialize)]
struct Server {
    /// `https://host`, without a slash at the end.
    url: String,
    /// The user whose library and favorites these are.
    user_id: String,
    /// The command that prints the API key, with its arguments.
    key_command: Vec<String>,
}

/// The connected server.
pub struct Jellyfin {
    server: Server,
    agent: ureq::Agent,
    /// The `Authorization` header, once the key command has printed the key.
    authorization: Mutex<Option<String>>,
}

/// A user of the server.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct User {
    id: String,
    name: String,
}

/// One page of a listing.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    items: Vec<Item>,
    /// How many items the whole listing has.
    total_record_count: usize,
}

/// An audio item. The server leaves out what it does not know, or sends 0.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    id: String,
    name: Option<String>,
    artists: Option<Vec<String>>,
    album: Option<String>,
    album_artist: Option<String>,
    genres: Option<Vec<String>>,
    production_year: Option<i64>,
    /// The track number.
    index_number: Option<i64>,
    /// The disc number.
    parent_index_number: Option<i64>,
    /// The duration, in units of 100 ns.
    run_time_ticks: Option<i64>,
    container: Option<String>,
    user_data: Option<UserData>,
    media_sources: Option<Vec<MediaSource>>,
}

/// What the user did with an item.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserData {
    is_favorite: bool,
}

/// A file of an item.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaSource {
    size: Option<i64>,
    /// In bits per second.
    bitrate: Option<i64>,
    media_streams: Option<Vec<MediaStream>>,
}

/// A stream of a file.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaStream {
    /// `Audio`, or an embedded picture's `EmbeddedImage`.
    r#type: String,
    codec: Option<String>,
    sample_rate: Option<i64>,
}

impl Jellyfin {
    fn new(server: Server) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(ANSWER))
            .build();
        Self {
            server,
            agent: config.into(),
            authorization: Mutex::new(None),
        }
    }

    /// The server `library` is connected to, if any.
    pub fn open(library: &Library) -> Result<Option<Self>> {
        let Some(setting) = library.setting(SETTING)? else {
            return Ok(None);
        };
        let server = serde_json::from_str(&setting).context("the jellyfin setting is damaged")?;
        Ok(Some(Self::new(server)))
    }

    /// Connects `library` to the server at `url` as its user `user`, once
    /// the server answers to the key `key_command` prints.
    pub fn connect(library: &Library, url: &str, user: &str, key_command: &[&str]) -> Result<()> {
        let url = url.trim_end_matches('/');
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "{url} is not an http or https address"
        );
        let mut jellyfin = Self::new(Server {
            url: url.to_owned(),
            user_id: String::new(),
            key_command: key_command.iter().map(|&arg| arg.to_owned()).collect(),
        });
        // A key is no user of its own: the user is looked up by name.
        let users: Vec<User> = jellyfin.get("/Users", &[])?;
        jellyfin.server.user_id = users
            .into_iter()
            .find(|known| known.name.eq_ignore_ascii_case(user))
            .with_context(|| format!("{url} has no user {user:?}"))?
            .id;
        library.set_setting(SETTING, &serde_json::to_string(&jellyfin.server)?)
    }

    /// The server's address.
    pub fn url(&self) -> &str {
        &self.server.url
    }

    /// The `Authorization` header; the first call runs the key command.
    fn authorization(&self) -> Result<String> {
        // The lock is held while the command runs: one thread asks for the
        // key, the others wait for it.
        let mut authorization = self
            .authorization
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(header) = &*authorization {
            return Ok(header.clone());
        }
        let (program, args) = self
            .server
            .key_command
            .split_first()
            .context("the key command is empty")?;
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot run the key command {program}"))?;
        if !output.status.success() {
            bail!(
                "the key command {program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let key = String::from_utf8(output.stdout)
            .with_context(|| format!("the key command {program} printed no text"))?;
        let key = key.trim();
        ensure!(!key.is_empty(), "the key command {program} printed nothing");
        Ok(authorization
            .insert(format!("MediaBrowser Token=\"{key}\""))
            .clone())
    }

    /// The server's JSON answer to a GET of `path` with `query`.
    fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let url = format!("{}{path}", self.server.url);
        self.agent
            .get(&url)
            .query_pairs(query.iter().copied())
            .header("Authorization", self.authorization()?)
            .call()
            .and_then(|mut answer| answer.body_mut().read_json())
            .with_context(|| format!("GET {url}"))
    }

    /// Lists the server's audio items into `library` and forgets the ones
    /// the server no longer has, adding what that did to `summary`.
    pub fn sync(
        &self,
        library: &mut Library,
        summary: &mut Summary,
        mut progress: impl FnMut(Progress),
    ) -> Result<()> {
        let mut known = library.known_remote()?;
        let mut seen = HashSet::new();
        let mut asked = 0;
        let total = loop {
            let page: Page = self.get(
                "/Items",
                &[
                    ("userId", &self.server.user_id),
                    ("includeItemTypes", "Audio"),
                    ("recursive", "true"),
                    ("fields", "Genres,MediaSources"),
                    ("enableUserData", "true"),
                    ("enableImages", "false"),
                    ("sortBy", "SortName"),
                    ("startIndex", &asked.to_string()),
                    ("limit", &PAGE.to_string()),
                ],
            )?;
            asked += page.items.len();
            let last = page.items.is_empty() || asked >= page.total_record_count;
            let mut batch = Vec::with_capacity(page.items.len());
            for item in page.items {
                // A listing that shifted between two pages repeats an item.
                if !seen.insert(item.id.clone()) {
                    continue;
                }
                if known.remove(&item.id).is_none() {
                    summary.added += 1;
                }
                batch.push(self.scanned(item)?);
            }
            library.store(&batch)?;
            progress(Progress {
                done: asked,
                total: page.total_record_count,
            });
            if last {
                break page.total_record_count;
            }
        };
        summary.tracks += seen.len();
        // A listing that shifted may also lack items the server still has.
        ensure!(
            seen.len() == total,
            "{} listed {} of its {total} tracks; scan again",
            self.server.url,
            seen.len()
        );
        let gone: Vec<i64> = known.into_values().collect();
        library.forget(&gone)?;
        summary.removed += gone.len();
        Ok(())
    }

    /// The library's row for `item`.
    fn scanned(&self, item: Item) -> Result<Scanned> {
        // The id becomes part of a URL and of a file name in the cache.
        ensure!(
            !item.id.is_empty()
                && item
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "{} lists an item with the id {:?}",
            self.server.url,
            item.id
        );
        let source = item
            .media_sources
            .and_then(|sources| sources.into_iter().next());
        let audio = source.as_ref().and_then(|source| {
            let streams = source.media_streams.as_ref()?;
            streams.iter().find(|stream| stream.r#type == "Audio")
        });
        let artist = item.artists.unwrap_or_default().join(", ");
        let album_artist = item
            .album_artist
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| artist.clone());
        Ok(Scanned {
            path: format!("{}/Audio/{}/stream?static=true", self.server.url, item.id),
            mtime: 0,
            size: source.as_ref().and_then(|source| source.size).unwrap_or(0),
            title: item.name.unwrap_or_default(),
            artist,
            album: item.album.unwrap_or_default(),
            album_artist,
            genre: item.genres.unwrap_or_default().join(", "),
            year: positive(item.production_year),
            track_no: positive(item.index_number),
            disc_no: positive(item.parent_index_number),
            duration_ms: item.run_time_ticks.unwrap_or(0).max(0).cast_unsigned() / 10_000,
            format: format(
                item.container.as_deref().unwrap_or_default(),
                audio
                    .and_then(|stream| stream.codec.as_deref())
                    .unwrap_or_default(),
            ),
            bitrate_kbps: positive(
                source
                    .as_ref()
                    .and_then(|source| source.bitrate)
                    .map(|bits| bits / 1000),
            ),
            sample_rate: positive(audio.and_then(|stream| stream.sample_rate)),
            remote_id: Some(item.id),
            favorite: Some(item.user_data.is_some_and(|data| data.is_favorite)),
        })
    }

    /// Marks the item `id` as a favorite of the user, or not.
    pub fn set_favorite(&self, id: &str, favorite: bool) -> Result<()> {
        let url = format!("{}/UserFavoriteItems/{id}", self.server.url);
        let authorization = self.authorization()?;
        let user = ("userId", self.server.user_id.as_str());
        let answer = if favorite {
            self.agent
                .post(&url)
                .query_pairs([user])
                .header("Authorization", authorization)
                .send_empty()
        } else {
            self.agent
                .delete(&url)
                .query_pairs([user])
                .header("Authorization", authorization)
                .call()
        };
        answer.with_context(|| {
            let method = if favorite { "POST" } else { "DELETE" };
            format!("{method} {url}")
        })?;
        Ok(())
    }
}

/// `n` when it is a number above 0: the server sends 0 for "none".
fn positive(n: Option<i64>) -> Option<u32> {
    n.and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
}

/// The format's name, as a scan of files names it. The server names a
/// container as ffmpeg does: `mov,mp4,m4a,3gp,3g2,mj2` is one of them.
fn format(container: &str, codec: &str) -> &'static str {
    match (container, codec) {
        ("flac", _) => "FLAC",
        ("mp3", _) => "MP3",
        ("ogg", "opus") => "Opus",
        ("ogg", _) => "Ogg Vorbis",
        ("wav", _) => "WAV",
        _ if container.split(',').any(|name| name == "mp4") => "MPEG-4",
        _ => "Audio",
    }
}
