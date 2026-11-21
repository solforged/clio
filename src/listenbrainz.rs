//! ListenBrainz as a place for listens: <https://listenbrainz.org> keeps a
//! user's listening history in the open.
//!
//! The user token is not stored. The settings keep a command that prints it,
//! run when the first request of a run needs it.

use std::{env, time::Duration};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    AGENT,
    library::{Library, Listen},
    scrobble::{Answer, Service},
    secret,
};

/// The setting holding the token command, as a JSON list.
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

/// A connected account.
pub struct ListenBrainz {
    /// The command that prints the user token.
    command: Vec<String>,
    /// The `Authorization` header, once the command has run.
    authorization: Option<String>,
    root: String,
    agent: ureq::Agent,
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
    fn new(command: Vec<String>) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(AGENT)
            .timeout_global(Some(ANSWER))
            // The server says why in the body of a refusal.
            .http_status_as_error(false)
            .build();
        Self {
            command,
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
        let command: Vec<String> =
            serde_json::from_str(&setting).context("the listenbrainz setting is damaged")?;
        Ok(Some(match held {
            Some(held) if held.command == command => held,
            _ => Self::new(command),
        }))
    }

    /// Connects `library` to the account whose user token `command` prints,
    /// once the server knows the token, and returns the account's name.
    pub fn connect(library: &Library, command: &[&str]) -> Result<String> {
        let mut service = Self::new(command.iter().map(|&arg| arg.to_owned()).collect());
        let url = format!("{}/1/validate-token", service.root);
        let authorization = service.authorization()?;
        let validity: Validity = service
            .agent
            .get(&url)
            .header("Authorization", authorization)
            .call()
            .and_then(|mut answer| answer.body_mut().read_json())
            .with_context(|| format!("GET {url}"))?;
        let name = validity
            .user_name
            .filter(|_| validity.valid)
            .context("ListenBrainz does not know the token")?;
        library.set_setting(SETTING, &serde_json::to_string(&service.command)?)?;
        Ok(name)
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
        let header = format!("Token {}", secret::read(&self.command)?);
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
        let why = answer
            .body_mut()
            .read_json::<Refusal>()
            .map_or_else(|_| "no reason given".to_owned(), |refusal| refusal.error);
        // 400 is the server's word for a submission it cannot read; any
        // other may pass: a token set right, a server back up.
        if status == 400 {
            Ok(Answer::Refused(why))
        } else {
            bail!("POST {url}: {status}: {why}")
        }
    }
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
