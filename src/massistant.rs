//! A Music Assistant server as a source of tracks: what it has from the
//! streaming services it is connected to. A scan lists the tracks of its
//! library into clio's, and favorites are marked on the server.
//!
//! The server hands out no audio to download. It plays on players, so the
//! daemon is one (see [`crate::sendspin`]), and to play a track here is to
//! ask the server to play it on that player.
//!
//! The access token is not stored. The settings keep a command that prints
//! it, run the first time a request needs it.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    library::{Library, Scanned},
    scan::{Progress, Summary},
    secret,
};

/// The setting holding the connected server.
const SETTING: &str = "massistant";

/// How the path of one of the server's tracks begins: the path is the
/// track's address in the server's library, `library://track/12`.
const TRACKS: &str = "library://track/";

/// Items per request of a listing.
const PAGE: usize = 500;

/// How long the server may take over one request.
const ANSWER: Duration = Duration::from_secs(30);

/// How long the server may take to know a player. One it meets for the
/// first time waits a quarter of a minute for its queue.
const MEETING: Duration = Duration::from_secs(30);

/// Where a Music Assistant server listens for Sendspin players.
const PLAYERS_PORT: u16 = 8927;

/// A connected server, as the settings keep it.
#[derive(Deserialize, Serialize)]
struct Server {
    /// `http://host:8095`, without a slash at the end.
    url: String,
    /// The command that prints the access token, with its arguments.
    token_command: Vec<String>,
}

/// The connected server.
pub struct MusicAssistant {
    server: Server,
    agent: ureq::Agent,
    /// The `Authorization` header, once the token command has printed the
    /// token.
    authorization: Mutex<Option<String>>,
}

/// An artist of a track or an album.
#[derive(Deserialize)]
struct Artist {
    name: String,
}

/// An album, as the listing of albums has it and as a track names its own.
#[derive(Deserialize)]
struct Album {
    item_id: String,
    name: String,
    year: Option<i64>,
    /// Whose album it is. A track's own album does not say.
    artists: Option<Vec<Artist>>,
}

/// A track. The server leaves out what it does not know, or sends 0.
#[derive(Deserialize)]
struct Item {
    item_id: String,
    name: String,
    /// What sets this recording apart from others of the name: `Live`.
    version: Option<String>,
    /// In seconds.
    duration: Option<u64>,
    favorite: Option<bool>,
    artists: Option<Vec<Artist>>,
    album: Option<Album>,
    track_number: Option<i64>,
    disc_number: Option<i64>,
    /// Where the server has the track from; the first is the one it plays.
    provider_mappings: Option<Vec<Mapping>>,
    /// The track's ids elsewhere, as pairs of what names it and the id.
    external_ids: Option<Vec<(String, String)>>,
    metadata: Option<Metadata>,
}

/// A track at one of the services the server has it from.
#[derive(Deserialize)]
struct Mapping {
    audio_format: Option<Format>,
}

/// How a service has a track's audio.
#[derive(Deserialize)]
struct Format {
    /// The codec's name: `flac`, `aac`.
    content_type: Option<String>,
    sample_rate: Option<i64>,
    /// In kilobits per second.
    bit_rate: Option<i64>,
}

/// What else the server knows about a track.
#[derive(Deserialize)]
struct Metadata {
    genres: Option<Vec<String>>,
}

/// The queue of a player.
#[derive(Deserialize)]
struct Queue {
    queue_id: String,
}

impl MusicAssistant {
    fn new(server: Server) -> Self {
        // The server says in the body why it refuses: `ask` reads it.
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(ANSWER))
            .http_status_as_error(false)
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
        let server = serde_json::from_str(&setting).context("the massistant setting is damaged")?;
        Ok(Some(Self::new(server)))
    }

    /// Connects `library` to the server at `url`, once the server answers
    /// to the token `token_command` prints. Returns how many tracks the
    /// server's library has.
    pub fn connect(library: &Library, url: &str, token_command: &[&str]) -> Result<u64> {
        let url = url.trim_end_matches('/');
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "{url} is not an http or https address"
        );
        let assistant = Self::new(Server {
            url: url.to_owned(),
            token_command: token_command.iter().map(|&arg| arg.to_owned()).collect(),
        });
        let tracks = assistant.ask("music/tracks/count", json!({}))?;
        library.set_setting(SETTING, &serde_json::to_string(&assistant.server)?)?;
        Ok(tracks)
    }

    /// The server's address.
    pub fn url(&self) -> &str {
        &self.server.url
    }

    /// Where the server listens for players: its host, at the Sendspin port.
    pub fn players(&self) -> String {
        let address = self
            .server
            .url
            .split_once("://")
            .map_or("", |(_, rest)| rest);
        let host = address.split('/').next().unwrap_or_default();
        // A port is what follows the last colon, unless that colon is one
        // of an IPv6 address in its brackets.
        let host = match host.rsplit_once(':') {
            Some((name, port)) if !port.contains(']') => name,
            _ => host,
        };
        format!("{host}:{PLAYERS_PORT}")
    }

    /// Whether the track at `path` is one of a Music Assistant server.
    pub fn has(path: &str) -> bool {
        path.starts_with(TRACKS)
    }

    /// The `Authorization` header; the first call runs the token command.
    fn authorization(&self) -> Result<String> {
        // The lock is held while the command runs: one thread asks for the
        // token, the others wait for it.
        let mut authorization = self
            .authorization
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(header) = &*authorization {
            return Ok(header.clone());
        }
        let token = secret::read(&self.server.token_command)?;
        Ok(authorization.insert(format!("Bearer {token}")).clone())
    }

    /// The server's answer to `command` with `args`. Every command goes to
    /// one address, by name.
    fn ask<T: DeserializeOwned>(&self, command: &str, args: Value) -> Result<T> {
        let url = format!("{}/api", self.server.url);
        let context = || format!("POST {url} for {command}");
        let mut answer = self
            .agent
            .post(&url)
            .header("Authorization", self.authorization()?)
            .send_json(json!({ "message_id": "clio", "command": command, "args": args }))
            .with_context(context)?;
        if !answer.status().is_success() {
            let why = answer.body_mut().read_to_string().unwrap_or_default();
            bail!(
                "{} refuses {command}: {} ({})",
                self.server.url,
                why.trim(),
                answer.status()
            );
        }
        answer.body_mut().read_json().with_context(context)
    }

    /// Calls `each` with every page of the listing `command` gives.
    fn list<T: DeserializeOwned>(
        &self,
        command: &str,
        mut args: Value,
        mut each: impl FnMut(Vec<T>) -> Result<()>,
    ) -> Result<()> {
        args["limit"] = PAGE.into();
        let mut asked = 0;
        loop {
            args["offset"] = asked.into();
            let page: Vec<T> = self.ask(command, args.clone())?;
            asked += page.len();
            let last = page.len() < PAGE;
            each(page)?;
            if last {
                return Ok(());
            }
        }
    }

    /// Lists the tracks of the server's library into `library` and forgets
    /// the ones the server no longer has, adding what that did to `summary`.
    pub fn sync(
        &self,
        library: &mut Library,
        summary: &mut Summary,
        mut progress: impl FnMut(Progress),
    ) -> Result<()> {
        // A track names its album, but not whose album it is: the albums do.
        let mut album_artists = HashMap::new();
        self.list(
            "music/albums/library_items",
            json!({}),
            |albums: Vec<Album>| {
                for album in albums {
                    album_artists.insert(album.item_id, names(album.artists));
                }
                Ok(())
            },
        )?;
        let total: usize = self.ask("music/tracks/count", json!({}))?;
        let mut known = library.known_remote(TRACKS)?;
        let mut seen = HashSet::new();
        // Only the full listing has the genres.
        let full = json!({ "summary": false });
        self.list("music/tracks/library_items", full, |items: Vec<Item>| {
            let mut batch = Vec::with_capacity(items.len());
            for item in items {
                // A listing that shifted between two pages repeats an item.
                if !seen.insert(item.item_id.clone()) {
                    continue;
                }
                if known.remove(&item.item_id).is_none() {
                    summary.added += 1;
                }
                batch.push(self.scanned(item, &album_artists)?);
            }
            library.store(&batch)?;
            progress(Progress {
                done: seen.len(),
                total: total.max(seen.len()),
            });
            Ok(())
        })?;
        summary.tracks += seen.len();
        let gone: Vec<i64> = known.into_values().collect();
        library.forget(&gone)?;
        summary.removed += gone.len();
        Ok(())
    }

    /// The library's row for `item`.
    fn scanned(&self, item: Item, album_artists: &HashMap<String, String>) -> Result<Scanned> {
        // The id becomes part of the track's address.
        ensure!(
            !item.item_id.is_empty() && item.item_id.bytes().all(|b| b.is_ascii_digit()),
            "{} lists a track with the id {:?}",
            self.server.url,
            item.item_id
        );
        let title = match item.version.as_deref() {
            None | Some("") => item.name,
            Some(version) => format!("{} ({version})", item.name),
        };
        let artist = names(item.artists);
        let album_artist = item
            .album
            .as_ref()
            .and_then(|album| album_artists.get(&album.item_id))
            .filter(|name| !name.is_empty())
            .unwrap_or(&artist)
            .clone();
        let audio = item
            .provider_mappings
            .and_then(|mappings| mappings.into_iter().next())
            .and_then(|mapping| mapping.audio_format);
        let recording_id = item
            .external_ids
            .unwrap_or_default()
            .into_iter()
            .find(|(kind, _)| kind == "musicbrainz_recordingid")
            .map(|(_, id)| id);
        Ok(Scanned {
            path: format!("{TRACKS}{}", item.item_id),
            mtime: 0,
            size: 0,
            title,
            artist,
            album_artist,
            genre: item
                .metadata
                .and_then(|metadata| metadata.genres)
                .unwrap_or_default()
                .join(", "),
            year: positive(item.album.as_ref().and_then(|album| album.year)),
            album: item.album.map(|album| album.name).unwrap_or_default(),
            track_no: positive(item.track_number),
            disc_no: positive(item.disc_number),
            duration_ms: item.duration.unwrap_or(0) * 1000,
            format: format(
                audio
                    .as_ref()
                    .and_then(|audio| audio.content_type.as_deref())
                    .unwrap_or_default(),
            ),
            bitrate_kbps: positive(audio.as_ref().and_then(|audio| audio.bit_rate)),
            sample_rate: positive(audio.as_ref().and_then(|audio| audio.sample_rate)),
            remote_id: Some(item.item_id),
            recording_id,
            favorite: Some(item.favorite.unwrap_or(false)),
        })
    }

    /// Marks the track `id` as a favorite on the server, or not.
    pub fn set_favorite(&self, id: &str, favorite: bool) -> Result<()> {
        if favorite {
            let item = format!("{TRACKS}{id}");
            self.ask("music/favorites/add_item", json!({ "item": item }))
        } else {
            let args = json!({ "media_type": "track", "library_item_id": id });
            self.ask("music/favorites/remove_item", args)
        }
    }

    /// The queue the server plays from on the player `player`, if it knows
    /// the player and the player is connected.
    fn queue(&self, player: &str) -> Result<Option<String>> {
        let args = json!({ "player_id": player });
        let queue: Option<Queue> = self.ask("player_queues/get_active_queue", args)?;
        Ok(queue.map(|queue| queue.queue_id))
    }

    /// Has the server do `command` with `args` on the queue of `player`.
    fn tell(&self, player: &str, command: &str, mut args: Value) -> Result<()> {
        let queue = self.queue(player)?;
        let queue = queue.with_context(|| format!("{} has lost this player", self.server.url))?;
        args["queue_id"] = queue.into();
        self.ask(&format!("player_queues/{command}"), args)
    }

    /// Has the server play the track at `path`, and nothing else, on
    /// `player`, waiting for the server to know the player. When it never
    /// does, `trouble` says what keeps the player from it, if it knows.
    pub fn play(
        &self,
        player: &str,
        path: &str,
        trouble: impl Fn() -> Option<String>,
    ) -> Result<()> {
        let deadline = Instant::now() + MEETING;
        while self.queue(player)?.is_none() {
            if Instant::now() >= deadline {
                let why = trouble().map(|why| format!(": {why}")).unwrap_or_default();
                bail!("{} does not know this player{why}", self.server.url);
            }
            thread::sleep(Duration::from_millis(500));
        }
        self.tell(
            player,
            "play_media",
            json!({ "media": path, "option": "replace" }),
        )
    }

    /// Has the server stop sending `player` its track.
    pub fn pause(&self, player: &str) -> Result<()> {
        self.tell(player, "pause", json!({}))
    }

    /// Has the server play the track of `player` from `position` on, also
    /// when it had stopped. The server counts in seconds.
    pub fn seek(&self, player: &str, position: Duration) -> Result<()> {
        self.tell(player, "seek", json!({ "position": position.as_secs() }))
    }
}

/// The names of `artists` in a line.
fn names(artists: Option<Vec<Artist>>) -> String {
    let names: Vec<String> = artists
        .unwrap_or_default()
        .into_iter()
        .map(|artist| artist.name)
        .collect();
    names.join(", ")
}

/// `n` when it is a number above 0: the server sends 0 for "none".
fn positive(n: Option<i64>) -> Option<u32> {
    n.and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
}

/// The format's name, as a scan of files names it, for the server's name of
/// a codec.
fn format(codec: &str) -> &'static str {
    match codec {
        "flac" => "FLAC",
        "mp3" => "MP3",
        "opus" => "Opus",
        "ogg" => "Ogg Vorbis",
        "wav" => "WAV",
        "aac" | "alac" | "m4a" | "mp4" => "MPEG-4",
        _ => "Audio",
    }
}
