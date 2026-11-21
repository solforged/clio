//! Last.fm as a place for listens.
//!
//! Three keys go with a scrobble: the key and the shared secret of an API
//! account, which anyone gets at <https://www.last.fm/api/account/create>,
//! and the session key that stands for a user who approved that account.
//! None is stored. The settings keep a command that prints the three, run
//! when the first request of a run needs them.

use std::{collections::BTreeMap, env, fmt, time::Duration};

use anyhow::{Context, Result};
use serde::{
    Deserialize,
    de::{DeserializeOwned, IgnoredAny},
};

use crate::{
    AGENT,
    library::{Library, Listen},
    scrobble::{Answer, Service},
    secret,
};

/// The setting holding the key command, as a JSON list.
const SETTING: &str = "lastfm";

/// What the service is called.
pub const NAME: &str = "Last.fm";

/// The root of the API.
const ROOT: &str = "https://ws.audioscrobbler.com/2.0/";

/// The environment variable that names another root: Libre.fm, for one,
/// speaks the same API.
const ROOT_VAR: &str = "CLIO_LASTFM_API";

/// Where a user approves an API account in the browser.
const APPROVAL: &str = "https://www.last.fm/api/auth/";

/// How long the server may take over one request.
const ANSWER: Duration = Duration::from_secs(20);

/// The error for a call with a parameter missing or wrong: the same call
/// gets the same answer again.
const INVALID_PARAMETERS: u32 = 6;

/// A connected account.
pub struct LastFm {
    /// The command that prints the keys.
    command: Vec<String>,
    /// The keys, once the command has run.
    keys: Option<Keys>,
    api: Api,
}

/// Where the calls go.
struct Api {
    root: String,
    agent: ureq::Agent,
}

/// What signs a call.
struct Keys {
    api_key: String,
    secret: String,
    /// The user's session key; empty before a user approved the account.
    session: String,
}

/// Last.fm's answer to a call it did not carry out.
#[derive(Debug, Deserialize)]
struct Failure {
    error: u32,
    message: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} (error {})", self.message, self.error)
    }
}

impl std::error::Error for Failure {}

/// Last.fm's answer to a call: why it did not carry it out, or what the
/// call is for.
#[derive(Deserialize)]
#[serde(untagged)]
enum Reply<T> {
    Failed(Failure),
    Done(T),
}

/// The answer to `auth.getToken`.
#[derive(Deserialize)]
struct Token {
    token: String,
}

/// The answer to `auth.getSession`.
#[derive(Deserialize)]
struct Granted {
    session: Session,
}

#[derive(Deserialize)]
struct Session {
    name: String,
    key: String,
}

/// The answer to `user.getInfo`.
#[derive(Deserialize)]
struct Info {
    user: User,
}

#[derive(Deserialize)]
struct User {
    name: String,
}

impl Keys {
    /// The keys `command` prints: the API key and the shared secret, and
    /// with `session` the session key after them. Space, line ends or
    /// commas part them.
    fn read(command: &[String], session: bool) -> Result<Self> {
        let printed = secret::read(command)?;
        let mut words = printed
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|word| !word.is_empty());
        let mut next = |what: &str| {
            let word = words.next().map(str::to_owned);
            word.with_context(|| format!("the key command printed no {what}"))
        };
        Ok(Self {
            api_key: next("API key")?,
            secret: next("shared secret")?,
            session: if session {
                next("session key")?
            } else {
                String::new()
            },
        })
    }
}

impl Api {
    fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(AGENT)
            .timeout_global(Some(ANSWER))
            // Last.fm says why in the body, whatever the status.
            .http_status_as_error(false)
            .build();
        Self {
            root: env::var(ROOT_VAR).unwrap_or_else(|_| ROOT.to_owned()),
            agent: config.into(),
        }
    }

    /// Calls `method` with `params`, signed with `keys`. The outer result is
    /// whether Last.fm answered, the inner one what it answered.
    fn call<T: DeserializeOwned>(
        &self,
        keys: &Keys,
        method: &str,
        mut params: BTreeMap<String, String>,
    ) -> Result<Result<T, Failure>> {
        params.insert("method".to_owned(), method.to_owned());
        params.insert("api_key".to_owned(), keys.api_key.clone());
        if !keys.session.is_empty() {
            params.insert("sk".to_owned(), keys.session.clone());
        }
        params.insert("api_sig".to_owned(), sign(&params, &keys.secret));
        // The format is no part of what is signed.
        params.insert("format".to_owned(), "json".to_owned());
        let reply: Reply<T> = self
            .agent
            .post(&self.root)
            .send_form(params)
            .and_then(|mut answer| answer.body_mut().read_json())
            .with_context(|| format!("{method} at {}", self.root))?;
        Ok(match reply {
            Reply::Done(done) => Ok(done),
            Reply::Failed(failure) => Err(failure),
        })
    }
}

impl LastFm {
    /// The account `library` is connected to, if any: `held` when it still
    /// is that one, so that its key command does not run again.
    pub fn open(library: &Library, held: Option<Self>) -> Result<Option<Self>> {
        let Some(setting) = library.setting(SETTING)? else {
            return Ok(None);
        };
        let command: Vec<String> =
            serde_json::from_str(&setting).context("the lastfm setting is damaged")?;
        Ok(Some(match held {
            Some(held) if held.command == command => held,
            _ => Self {
                command,
                keys: None,
                api: Api::new(),
            },
        }))
    }

    /// Has a user approve the API account whose key and shared secret
    /// `command` prints, and returns the user's name and session key.
    /// `approve` gets the address the user approves at, and returns once
    /// that is done.
    pub fn authorize(
        command: &[&str],
        approve: impl FnOnce(&str) -> Result<()>,
    ) -> Result<(String, String)> {
        let command: Vec<String> = command.iter().map(|&arg| arg.to_owned()).collect();
        let keys = Keys::read(&command, false)?;
        let api = Api::new();
        let Token { token } = api.call(&keys, "auth.getToken", BTreeMap::new())??;
        approve(&format!(
            "{APPROVAL}?api_key={}&token={token}",
            keys.api_key
        ))?;
        let params = BTreeMap::from([("token".to_owned(), token)]);
        let Granted { session } = api.call(&keys, "auth.getSession", params)??;
        Ok((session.name, session.key))
    }

    /// Connects `library` to the account whose keys `command` prints, once
    /// Last.fm knows them, and returns the account's name.
    pub fn connect(library: &Library, command: &[&str]) -> Result<String> {
        let command: Vec<String> = command.iter().map(|&arg| arg.to_owned()).collect();
        let keys = Keys::read(&command, true)?;
        // Without a user named, the answer is about the session's.
        let Info { user } = Api::new().call(&keys, "user.getInfo", BTreeMap::new())??;
        library.set_setting(SETTING, &serde_json::to_string(&command)?)?;
        Ok(user.name)
    }

    /// Disconnects `library`: no listen goes to the account any more, and
    /// none waits for it.
    pub fn disconnect(library: &Library) -> Result<()> {
        library.unset_setting(SETTING)?;
        library.forget_unsent(NAME)
    }

    /// Calls `method` with `params`, signed with the account's keys; the
    /// first call runs the key command.
    fn call(
        &mut self,
        method: &str,
        params: BTreeMap<String, String>,
    ) -> Result<Result<IgnoredAny, Failure>> {
        let keys = match &mut self.keys {
            Some(keys) => keys,
            unread => unread.insert(Keys::read(&self.command, true)?),
        };
        self.api.call(keys, method, params)
    }
}

impl Service for LastFm {
    fn name(&self) -> &'static str {
        NAME
    }

    fn playing(&mut self, listen: &Listen) -> Result<()> {
        let mut params = BTreeMap::new();
        describe(&mut params, listen, "");
        self.call("track.updateNowPlaying", params)??;
        Ok(())
    }

    fn submit(&mut self, listens: &[Listen]) -> Result<Answer> {
        let mut params = BTreeMap::new();
        for (at, listen) in listens.iter().enumerate() {
            let at = format!("[{at}]");
            describe(&mut params, listen, &at);
            params.insert(format!("timestamp{at}"), listen.listened_at.to_string());
        }
        match self.call("track.scrobble", params)? {
            Ok(_) => Ok(Answer::Taken),
            Err(failure) if failure.error == INVALID_PARAMETERS => {
                Ok(Answer::Refused(failure.message))
            }
            // A wrong key, a revoked session, a server that is down: the
            // listens are fine, and wait.
            Err(failure) => Err(failure.into()),
        }
    }
}

/// Adds what Last.fm takes of `listen` to `params`, each name with `at`
/// after it: `[3]` for the fourth scrobble of a batch. What is not known is
/// left out.
fn describe(params: &mut BTreeMap<String, String>, listen: &Listen, at: &str) {
    let mut add = |name: &str, value: String| {
        params.insert(format!("{name}{at}"), value);
    };
    add("artist", listen.artist.clone());
    add("track", listen.title.clone());
    add("duration", (listen.duration_ms / 1000).to_string());
    if !listen.album.is_empty() {
        add("album", listen.album.clone());
    }
    if let Some(number) = listen.track_no {
        add("trackNumber", number.to_string());
    }
    if let Some(id) = &listen.recording_id {
        add("mbid", id.clone());
    }
}

/// The signature of a call: the MD5 of every parameter, name then value, in
/// the order of the names as bytes, and of the shared secret after them.
fn sign(params: &BTreeMap<String, String>, secret: &str) -> String {
    let mut signed = String::new();
    for (name, value) in params {
        signed.push_str(name);
        signed.push_str(value);
    }
    signed.push_str(secret);
    format!("{:x}", md5::compute(signed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_is_signed_in_the_byte_order_of_its_names() {
        // `artist[10]` comes before `artist[1]`: `0` sorts before `]`.
        let params = BTreeMap::from(
            [
                ("method", "track.scrobble"),
                ("api_key", "test-key"),
                ("sk", "test-session"),
                ("artist[1]", "Jeremy Soule"),
                ("artist[10]", "朝倉紀行"),
                ("track[1]", "The Menu"),
                ("track[10]", "Hyouteki"),
                ("timestamp[1]", "1795300000"),
                ("timestamp[10]", "1795300200"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        // What Python's hashlib makes of the same parameters, joined by
        // hand in that order with the secret after them.
        assert_eq!(
            sign(&params, "mysecret"),
            "51a506813e7fc74d5290c090651916cb"
        );
    }
}
