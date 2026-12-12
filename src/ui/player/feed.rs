//! The daemon event feed: a background thread that keeps a subscription alive and tells the UI
//! thread when it is attached, what the daemon announced, and when the daemon went away.

use crate::daemon::{DaemonEvent, subscribe_events_attached};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use tern_sdk::Waker;

const FIRST_RETRY: Duration = Duration::from_millis(250);
const LONGEST_RETRY: Duration = Duration::from_secs(5);

/// What the feed thread reports, in order.
#[derive(Debug)]
pub enum Feed {
    /// A subscription is up. The daemon follows it with a full `State` event.
    Connected,
    Event(DaemonEvent),
    /// The subscription is gone or could not be made; the thread keeps retrying with backoff.
    Offline(String),
}

pub struct FeedHandle {
    pub rx: Receiver<Feed>,
    retry: Sender<()>,
}

impl FeedHandle {
    /// Cuts the current backoff short: attach again right now.
    pub fn retry_now(&self) {
        let _ = self.retry.send(());
    }
}

/// Starts the feed. `waker` interrupts the UI thread's wait for input whenever something is queued.
/// The thread ends with the handle (or when the receiver is dropped).
pub fn spawn(socket: PathBuf, waker: Option<Waker>) -> FeedHandle {
    let (tx, rx) = mpsc::channel::<Feed>();
    let (retry, retry_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let notify = |feed: Feed| -> Result<(), io::Error> {
            tx.send(feed)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "player closed"))?;
            if let Some(w) = &waker {
                w.wake();
            }
            Ok(())
        };
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            let _ = notify(Feed::Offline("could not start the event runtime".into()));
            return;
        };

        let mut delay = FIRST_RETRY;
        let mut reported = false;
        loop {
            let mut attached = false;
            let result = rt.block_on(subscribe_events_attached(&socket, |event| {
                if !attached {
                    attached = true;
                    notify(Feed::Connected)?;
                }
                notify(Feed::Event(event))
            }));
            if attached {
                delay = FIRST_RETRY;
                reported = false;
            }
            if !reported {
                let reason = match result {
                    Ok(()) => "the daemon closed the connection".to_string(),
                    Err(e) => e.to_string(),
                };
                if notify(Feed::Offline(reason)).is_err() {
                    return;
                }
                reported = true;
            }
            match retry_rx.recv_timeout(delay) {
                Ok(()) => delay = FIRST_RETRY,
                Err(RecvTimeoutError::Timeout) => delay = (delay * 2).min(LONGEST_RETRY),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    FeedHandle { rx, retry }
}
