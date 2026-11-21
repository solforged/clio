//! ListenBrainz as a place for listens and a source of recommendations:
//! <https://listenbrainz.org> keeps a user's listening history in the open,
//! and makes playlists from it.
//!
//! The user token is not stored. The settings keep a command that prints it,
//! run when the first request of a run needs it.

use std::{env, time::Duration};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    AGENT,
    library::{Library, Listen},
    scrobble::{Answer, Service},
    secret,
};

/// The setting holding the connected account.
const SETTING: &str = "listenbrainz";

/// What the service is called.
pub const NAME: &str = "ListenBrainz";

/// The root of the API.
const ROOT: &str = "https://api.listenbrainz.org";

/// The environment variable that names another root: a server of one's own
/// speaks the same API.
const ROOT_VAR: &str = "CLIO_LISTENBRAINZ_API";

/// How long the server may take over one request.
const ANSWER: Duration = Duration::from_secs(20);

/// A connected account, as the settings keep it.
#[derive(Deserialize, PartialEq, Serialize)]
struct Account {
    /// The account's name: what the server made for it is asked for by name.
    user: String,
    /// The command that prints the user token, with its arguments.
    token_command: Vec<String>,
}

/// A connected account.
pub struct ListenBrainz {
    account: Account,
    /// The `Authorization` header, once the token command has run.
    authorization: Option<String>,
    root: String,
    agent: ureq::Agent,
}

/// A playlist the server made for an account.
#[derive(Clone, Debug)]
pub struct Playlist {
    /// Its id at the server.
    pub id: String,
    pub title: String,
    /// What is in it, in its order; nothing in a listing of playlists.
    pub recordings: Vec<Recording>,
}

/// One recording of a playlist. What the server does not know is empty.
#[derive(Clone, Debug)]
pub struct Recording {
    /// Its id at MusicBrainz.
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
}

/// The playlists made for an account, as the server lists them.
#[derive(Deserialize)]
struct Listed {
    playlists: Vec<Wrapped>,
}

/// How the server hands over a playlist.
#[derive(Deserialize)]
struct Wrapped {
    playlist: Jspf,
}

/// A playlist in JSPF, the format the server writes playlists in:
/// <https://musicbrainz.org/doc/jspf>.
#[derive(Deserialize)]
struct Jspf {
    /// Where the playlist is: `https://listenbrainz.org/playlist/ID`.
    identifier: String,
    title: String,
    #[serde(default)]
    track: Vec<JspfTrack>,
}

#[derive(Deserialize)]
struct JspfTrack {
    /// Where the recording is: `https://musicbrainz.org/recording/ID`.
    identifier: Vec<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    creator: String,
    #[serde(default)]
    album: String,
    /// In milliseconds.
    duration: Option<u64>,
}

impl From<Jspf> for Playlist {
    fn from(jspf: Jspf) -> Self {
        let recordings = jspf.track.into_iter().map(|track| Recording {
            id: track
                .identifier
                .first()
                .map(|url| id(url))
                .unwrap_or_default()
                .to_owned(),
            title: track.title,
            artist: track.creator,
            album: track.album,
            duration_ms: track.duration,
        });
        Self {
            id: id(&jspf.identifier).to_owned(),
            title: jspf.title,
            recordings: recordings.collect(),
        }
    }
}

/// What the server says of a token.
#[derive(Deserialize)]
struct Validity {
    valid: bool,
    user_name: Option<String>,
}

/// What the server says when it does not take a request.
#[derive(Deserialize)]
struct Refusal {
    error: String,
}

/// The body of a submission.
#[derive(Serialize)]
struct Submission<'a> {
    listen_type: &'static str,
    payload: Vec<Payload<'a>>,
}

/// One listen of a submission. What is not known is left out.
#[derive(Serialize)]
struct Payload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    listened_at: Option<u64>,
    track_metadata: Metadata<'a>,
}

#[derive(Serialize)]
struct Metadata<'a> {
    artist_name: &'a str,
    track_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_name: Option<&'a str>,
    additional_info: Info<'a>,
}

#[derive(Serialize)]
struct Info<'a> {
    media_player: &'static str,
    submission_client: &'static str,
    submission_client_version: &'static str,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracknumber: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording_mbid: Option<&'a str>,
}

impl<'a> Payload<'a> {
    /// `listen` as the server reads it, listened to at `listened_at`.
    fn new(listen: &'a Listen, listened_at: Option<u64>) -> Self {
        Self {
            listened_at,
            track_metadata: Metadata {
                artist_name: &listen.artist,
                track_name: &listen.title,
                release_name: Some(listen.album.as_str()).filter(|album| !album.is_empty()),
                additional_info: Info {
                    media_player: "clio",
                    submission_client: "clio",
                    submission_client_version: env!("CARGO_PKG_VERSION"),
                    duration_ms: listen.duration_ms,
                    tracknumber: listen.track_no,
                    recording_mbid: listen.recording_id.as_deref(),
                },
            },
        }
    }
}

impl ListenBrainz {
    fn new(account: Account) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(AGENT)
            .timeout_global(Some(ANSWER))
            // The server says why in the body of a refusal.
            .http_status_as_error(false)
            .build();
        Self {
            account,
            authorization: None,
            root: env::var(ROOT_VAR).unwrap_or_else(|_| ROOT.to_owned()),
            agent: config.into(),
        }
    }

    /// The account `library` is connected to, if any: `held` when it still
    /// is that one, so that its token command does not run again.
    pub fn open(library: &Library, held: Option<Self>) -> Result<Option<Self>> {
        let Some(setting) = library.setting(SETTING)? else {
            return Ok(None);
        };
        let account: Account =
            serde_json::from_str(&setting).context("the listenbrainz setting is damaged")?;
        Ok(Some(match held {
            Some(held) if held.account == account => held,
            _ => Self::new(account),
        }))
    }

    /// Connects `library` to the account whose user token `command` prints,
    /// once the server knows the token, and returns the account's name.
    pub fn connect(library: &Library, command: &[&str]) -> Result<String> {
        let mut service = Self::new(Account {
            user: String::new(),
            token_command: command.iter().map(|&arg| arg.to_owned()).collect(),
        });
        let url = format!("{}/1/validate-token", service.root);
        let authorization = service.authorization()?;
        let validity: Validity = service
            .agent
            .get(&url)
            .header("Authorization", authorization)
            .call()
            .and_then(|mut answer| answer.body_mut().read_json())
            .with_context(|| format!("GET {url}"))?;
        service.account.user = validity
            .user_name
            .filter(|_| validity.valid)
            .context("ListenBrainz does not know the token")?;
        library.set_setting(SETTING, &serde_json::to_string(&service.account)?)?;
        Ok(service.account.user)
    }

    /// Disconnects `library`: no listen goes to the account any more, and
    /// none waits for it.
    pub fn disconnect(library: &Library) -> Result<()> {
        library.unset_setting(SETTING)?;
        library.forget_unsent(NAME)
    }

    /// The `Authorization` header; the first call runs the token command.
    fn authorization(&mut self) -> Result<String> {
        if let Some(header) = &self.authorization {
            return Ok(header.clone());
        }
        let header = format!("Token {}", secret::read(&self.account.token_command)?);
        Ok(self.authorization.insert(header).clone())
    }

    /// Submits `payload` as a `listen_type`.
    fn post(&mut self, listen_type: &'static str, payload: Vec<Payload>) -> Result<Answer> {
        let url = format!("{}/1/submit-listens", self.root);
        let authorization = self.authorization()?;
        let mut answer = self
            .agent
            .post(&url)
            .header("Authorization", authorization)
            .send_json(Submission {
                listen_type,
                payload,
            })
            .with_context(|| format!("POST {url}"))?;
        let status = answer.status().as_u16();
        if status == 200 {
            return Ok(Answer::Taken);
        }
        let why = why(&mut answer);
        // 400 is the server's word for a submission it cannot read; any
        // other may pass: a token set right, a server back up.
        if status == 400 {
            Ok(Answer::Refused(why))
        } else {
            bail!("POST {url}: {status}: {why}")
        }
    }

    /// The account's name.
    pub fn user(&self) -> &str {
        &self.account.user
    }

    /// The playlists the server made for the account, the newest first, each
    /// without its recordings: jams of a day and of a week, a week's
    /// exploration, a year's discoveries. Anyone may read them, so no token
    /// goes along. The server lists the 25 newest.
    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        let user = segment(&self.account.user);
        let listed: Listed = self.get(&format!("/1/user/{user}/playlists/createdfor"))?;
        let playlists = listed.playlists.into_iter();
        Ok(playlists.map(|wrapped| wrapped.playlist.into()).collect())
    }

    /// The playlist `id` with its recordings.
    pub fn playlist(&self, id: &str) -> Result<Playlist> {
        let wrapped: Wrapped = self.get(&format!("/1/playlist/{}", segment(id)))?;
        Ok(wrapped.playlist.into())
    }

    /// The server's JSON answer to a GET of `path`.
    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{path}", self.root);
        let mut answer = self
            .agent
            .get(&url)
            .call()
            .with_context(|| format!("GET {url}"))?;
        let status = answer.status().as_u16();
        if status != 200 {
            bail!("GET {url}: {status}: {}", why(&mut answer));
        }
        answer
            .body_mut()
            .read_json()
            .with_context(|| format!("GET {url}"))
    }
}

/// Why the server did not take a request, as its answer says.
fn why(answer: &mut ureq::http::Response<ureq::Body>) -> String {
    answer
        .body_mut()
        .read_json::<Refusal>()
        .map_or_else(|_| "no reason given".to_owned(), |refusal| refusal.error)
}

/// The id at the end of `url`: `https://musicbrainz.org/recording/ID`.
fn id(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or_default()
}

/// `name` as one segment of a URL's path: a byte that is not a letter, a
/// digit or one of `-._~` goes as `%` and its two hex digits.
fn segment(name: &str) -> String {
    let mut segment = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            segment.push(char::from(byte));
        } else {
            segment.push_str(&format!("%{byte:02X}"));
        }
    }
    segment
}

impl Service for ListenBrainz {
    fn name(&self) -> &'static str {
        NAME
    }

    fn playing(&mut self, listen: &Listen) -> Result<()> {
        // What plays now has no time it was listened to at.
        match self.post("playing_now", vec![Payload::new(listen, None)])? {
            Answer::Taken => Ok(()),
            Answer::Refused(why) => bail!("{why}"),
        }
    }

    fn submit(&mut self, listens: &[Listen]) -> Result<Answer> {
        // A `single` is one listen that just ended; more are an `import`.
        let listen_type = if listens.len() == 1 {
            "single"
        } else {
            "import"
        };
        let payload = listens
            .iter()
            .map(|listen| Payload::new(listen, Some(listen.listened_at)))
            .collect();
        self.post(listen_type, payload)
    }
}
