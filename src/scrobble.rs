//! Scrobbling: telling the listening services what plays. A track that
//! played long enough is a listen. The library keeps it, and each connected
//! service gets it: at once, or with a later one when the service could not
//! be reached.
//!
//! One thread does all of it, so the player never waits for a service, and
//! no listen is sent twice. What goes wrong with the sending it writes to
//! the log and tells the player, for whoever watches the player.

use std::{
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

use crate::{
    counted,
    lastfm::LastFm,
    library::{Library, Listen, Track},
    listenbrainz::ListenBrainz,
    paths,
};

/// A track no longer than this is no listen, however long it played.
const SHORTEST: Duration = Duration::from_secs(30);

/// A track that played this long is a listen, even when that is less than
/// half of it.
const ENOUGH: Duration = Duration::from_secs(4 * 60);

/// Listens per request: as many as Last.fm takes.
const BATCH: usize = 50;

/// A service that keeps a user's listens.
pub trait Service {
    /// Its name: what the user reads, and what the listens it has yet to
    /// get are filed under.
    fn name(&self) -> &'static str;

    /// Tells it that the track of `listen` began to play.
    fn playing(&mut self, listen: &Listen) -> Result<()>;

    /// Sends it `listens`, at most [`BATCH`] of them. An error means that it
    /// may take them later.
    fn submit(&mut self, listens: &[Listen]) -> Result<Answer>;
}

/// What a service did with the listens sent to it.
pub enum Answer {
    /// It has them.
    Taken,
    /// It will not take them as they are, now or later, and says why.
    Refused(String),
}

/// What the player tells the scrobbler about a track.
pub enum Notice {
    /// It began to play.
    Playing(Listen),
    /// It was left, having played long enough to count.
    Listened(Listen),
}

/// How a loaded track has been heard so far: when it began, and for how long
/// it has played, pauses left out.
#[derive(Default)]
pub struct Heard {
    began: Option<SystemTime>,
    /// How long it played before the last pause.
    before: Duration,
    /// Since when it plays; `None` while it does not.
    since: Option<Instant>,
}

impl Heard {
    /// The track plays: for the first time, or again after a pause.
    pub fn run(&mut self) {
        self.began.get_or_insert_with(SystemTime::now);
        self.since.get_or_insert_with(Instant::now);
    }

    /// The track is paused, or left.
    pub fn stand(&mut self) {
        if let Some(since) = self.since.take() {
            self.before += since.elapsed();
        }
    }

    /// `track` as a listen, once it has begun to play.
    pub fn listen(&self, track: &Track) -> Option<Listen> {
        let began = self.began?.duration_since(UNIX_EPOCH).ok()?;
        Some(Listen {
            listened_at: began.as_secs(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            track_no: track.track_no,
            duration_ms: track.duration_ms,
            recording_id: track.recording_id.clone(),
        })
    }

    /// Whether `track` has played long enough to count as listened to.
    pub fn counts(&self, track: &Track) -> bool {
        let played = self.before + self.since.map_or(Duration::ZERO, |since| since.elapsed());
        enough(Duration::from_millis(track.duration_ms), played)
    }
}

/// Whether a track of `length` that played for `played` counts as listened
/// to. The services share the rule: more than half a minute long, and heard
/// for half its length or four minutes.
fn enough(length: Duration, played: Duration) -> bool {
    length > SHORTEST && played >= (length / 2).min(ENOUGH)
}

/// Whether `listen` names what a service must know of a track.
fn named(listen: &Listen) -> bool {
    !listen.title.is_empty() && !listen.artist.is_empty()
}

/// The scrobbler's state: its own connection to the library, and the
/// connected services.
struct Scrobbler {
    library: Library,
    listenbrainz: Option<ListenBrainz>,
    lastfm: Option<LastFm>,
}

impl Scrobbler {
    /// The library and the connected services. A service connected since the
    /// last look is found here, and one that still is keeps the keys its
    /// command printed.
    fn services(&mut self) -> Result<(&mut Library, Vec<&mut dyn Service>)> {
        self.listenbrainz = ListenBrainz::open(&self.library, self.listenbrainz.take())?;
        self.lastfm = LastFm::open(&self.library, self.lastfm.take())?;
        let mut services: Vec<&mut dyn Service> = Vec::new();
        if let Some(service) = &mut self.listenbrainz {
            services.push(service);
        }
        if let Some(service) = &mut self.lastfm {
            services.push(service);
        }
        Ok((&mut self.library, services))
    }

    /// Tells the services that the track of `listen` began to play. Nothing
    /// is lost when one does not hear of it, so only the log learns why.
    fn playing(&mut self, listen: &Listen) {
        if !named(listen) {
            return;
        }
        match self.services() {
            Ok((_, services)) => {
                for service in services {
                    if let Err(e) = service.playing(listen) {
                        eprintln!("clio: {}: {e:#}", service.name());
                    }
                }
            }
            Err(e) => eprintln!("clio: scrobbling: {e:#}"),
        }
    }

    /// Records `listen` and sends the services what they have yet to get.
    /// Returns what went wrong with the sending.
    fn listened(&mut self, listen: &Listen) -> Result<Vec<String>> {
        let (library, services) = self.services()?;
        // No service takes a listen without a title and an artist: such a
        // one stays here.
        let names: Vec<&str> = if named(listen) {
            services.iter().map(|service| service.name()).collect()
        } else {
            Vec::new()
        };
        library.add_listen(listen, &names)?;
        send(library, services)
    }

    /// Sends the services what they have yet to get. Returns what went wrong
    /// with it.
    fn flush(&mut self) -> Result<Vec<String>> {
        let (library, services) = self.services()?;
        send(library, services)
    }
}

/// Sends each of `services` the listens `library` holds for it, the oldest
/// first, until none is left or the service cannot be reached. Returns what
/// went wrong, each trouble with the name of its service.
fn send(library: &mut Library, services: Vec<&mut dyn Service>) -> Result<Vec<String>> {
    let mut troubles = Vec::new();
    for service in services {
        let name = service.name();
        loop {
            let waiting = library.unsent(name, BATCH)?;
            if waiting.is_empty() {
                break;
            }
            let (ids, listens): (Vec<i64>, Vec<Listen>) = waiting.into_iter().unzip();
            match service.submit(&listens) {
                Ok(Answer::Taken) => {}
                // Asking again would get the same answer: they wait no
                // longer.
                Ok(Answer::Refused(why)) => {
                    let listens = counted(listens.len() as u64, "listen");
                    troubles.push(format!("{name} refused {listens}: {why}"));
                }
                // They wait for the next listen, or the player's next start.
                Err(e) => {
                    troubles.push(format!("{name}: {e:#}"));
                    break;
                }
            }
            library.sent(name, &ids)?;
        }
    }
    Ok(troubles)
}

/// Starts the scrobbler's thread and returns where its notices go. After
/// every round of sending, `told` hears what went wrong with it, or `None`;
/// either way, what waits for the services may have changed. The thread ends
/// once the sender is dropped and what it was told is done.
pub fn start(told: impl Fn(Option<String>) + Send + 'static) -> (Sender<Notice>, JoinHandle<()>) {
    let (tx, notices) = mpsc::channel();
    let thread = thread::spawn(move || {
        // The log gets a line for each trouble, `told` one for them all.
        let tell = |sent: Result<Vec<String>>| {
            let troubles = sent.unwrap_or_else(|e| vec![format!("scrobbling: {e:#}")]);
            for trouble in &troubles {
                eprintln!("clio: {trouble}");
            }
            told((!troubles.is_empty()).then(|| troubles.join("; ")));
        };
        let library = paths::database().and_then(|path| Library::open(&path));
        let mut scrobbler = match library {
            Ok(library) => Scrobbler {
                library,
                listenbrainz: None,
                lastfm: None,
            },
            Err(e) => return tell(Err(e.context("no library to keep listens in"))),
        };
        // What an earlier run could not send goes first.
        tell(scrobbler.flush());
        for notice in notices {
            match notice {
                Notice::Playing(listen) => scrobbler.playing(&listen),
                Notice::Listened(listen) => tell(scrobbler.listened(&listen)),
            }
        }
    });
    (tx, thread)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use anyhow::anyhow;

    use super::*;

    /// A service that answers as scripted and remembers the listens it was
    /// sent, by the second each began at.
    struct Scripted {
        name: &'static str,
        answers: Vec<Result<Answer>>,
        got: Vec<Vec<u64>>,
    }

    impl Scripted {
        fn new(name: &'static str, answers: Vec<Result<Answer>>) -> Self {
            Self {
                name,
                answers,
                got: Vec::new(),
            }
        }
    }

    impl Service for Scripted {
        fn name(&self) -> &'static str {
            self.name
        }

        fn playing(&mut self, _: &Listen) -> Result<()> {
            Ok(())
        }

        fn submit(&mut self, listens: &[Listen]) -> Result<Answer> {
            self.got
                .push(listens.iter().map(|listen| listen.listened_at).collect());
            self.answers.remove(0)
        }
    }

    /// A library holding listens that began at `seconds`, each for
    /// `services`.
    fn library(seconds: impl IntoIterator<Item = u64>, services: &[&str]) -> Library {
        let mut library = Library::open(Path::new(":memory:")).unwrap();
        for at in seconds {
            library.add_listen(&listen(at), services).unwrap();
        }
        library
    }

    fn listen(listened_at: u64) -> Listen {
        Listen {
            listened_at,
            title: "Title".to_owned(),
            artist: "Artist".to_owned(),
            album: String::new(),
            track_no: None,
            duration_ms: 200_000,
            recording_id: None,
        }
    }

    /// The listens `service` has yet to get.
    fn waiting(library: &Library, service: &str) -> Vec<u64> {
        let unsent = library.unsent(service, 1000).unwrap();
        unsent.iter().map(|(_, l)| l.listened_at).collect()
    }

    #[test]
    fn a_listen_is_half_the_track_or_four_minutes_of_a_track_over_half_a_minute() {
        let secs = Duration::from_secs;
        assert!(enough(secs(200), secs(100)));
        assert!(!enough(secs(200), secs(99)));
        // An hour of music counts after four minutes.
        assert!(enough(secs(3600), secs(240)));
        assert!(!enough(secs(3600), secs(239)));
        // A jingle never does.
        assert!(!enough(secs(30), secs(30)));
        assert!(enough(secs(31), secs(16)));
    }

    #[test]
    fn listens_go_out_oldest_first_in_batches() {
        let last = BATCH as u64 + 2;
        let mut library = library(1..=last, &["A"]);
        let mut service = Scripted::new("A", vec![Ok(Answer::Taken), Ok(Answer::Taken)]);
        let troubles = send(&mut library, vec![&mut service]).unwrap();
        assert!(troubles.is_empty());
        assert_eq!(service.got.len(), 2);
        assert_eq!(service.got[0], (1..=BATCH as u64).collect::<Vec<_>>());
        assert_eq!(service.got[1], [last - 1, last]);
        assert!(waiting(&library, "A").is_empty());
    }

    #[test]
    fn listens_wait_for_a_service_that_cannot_be_reached() {
        let mut library = library(1..=2, &["A"]);
        let mut service = Scripted::new("A", vec![Err(anyhow!("no route")), Ok(Answer::Taken)]);
        let troubles = send(&mut library, vec![&mut service]).unwrap();
        assert_eq!(troubles.len(), 1);
        assert_eq!(waiting(&library, "A"), [1, 2]);
        // The next listen takes them along, ahead of itself.
        library.add_listen(&listen(3), &["A"]).unwrap();
        let troubles = send(&mut library, vec![&mut service]).unwrap();
        assert!(troubles.is_empty());
        assert_eq!(service.got, [vec![1, 2], vec![1, 2, 3]]);
        assert!(waiting(&library, "A").is_empty());
    }

    #[test]
    fn refused_listens_stop_waiting_but_stay_in_the_library() {
        let mut library = library(1..=1, &["A"]);
        let mut service = Scripted::new("A", vec![Ok(Answer::Refused("bad".to_owned()))]);
        let troubles = send(&mut library, vec![&mut service]).unwrap();
        assert_eq!(troubles.len(), 1);
        assert!(waiting(&library, "A").is_empty());
        assert_eq!(library.listens(10).unwrap().len(), 1);
    }

    #[test]
    fn each_service_gets_its_own_listens_whatever_the_other_does() {
        let mut library = library(1..=1, &["A", "B"]);
        // Made while only B was connected.
        library.add_listen(&listen(2), &["B"]).unwrap();
        let mut a = Scripted::new("A", vec![Err(anyhow!("no route"))]);
        let mut b = Scripted::new("B", vec![Ok(Answer::Taken)]);
        let troubles = send(&mut library, vec![&mut a, &mut b]).unwrap();
        // The trouble says whose it is.
        assert_eq!(troubles.len(), 1);
        assert!(troubles[0].starts_with("A:"));
        assert_eq!(a.got, [vec![1]]);
        assert_eq!(b.got, [vec![1, 2]]);
        assert_eq!(waiting(&library, "A"), [1]);
        assert!(waiting(&library, "B").is_empty());
    }
}
