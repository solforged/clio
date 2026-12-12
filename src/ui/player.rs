//! `clio player`: the fullscreen TSP surface for browsing the library and driving playback.
//!
//! The state is one [`PlayerApp`]; keys and pointer events become [`PlayerMsg`]s; a `Shell` applies
//! each message (local database reads, daemon requests) and the surface is rendered again from the
//! state. A background feed keeps the daemon's events flowing in. This file holds the vocabulary
//! the parts share.

mod app;
mod cover;
mod feed;
mod filter;
mod keys;
mod shell;
mod state;
mod view;

pub use self::app::PlayerApp;
pub use self::shell::run_player;
pub use self::state::PlayerOptions;

use self::filter::FilterEdit;
use crate::model::Idiom;
use crate::player::queue::QueueEntry;
use crate::store::SortBy;
use serde::{Deserialize, Serialize};

/// A pane narrower than this many columns gets the stacked, compact layout.
pub const NARROW_COLS: u32 = 90;

/// A pane narrower than this has too little width left beside the card for the table's full set of
/// columns, so the table keeps the name with its artist and one number.
pub const TIGHT_COLS: u32 = 125;

/// `1 track`, `2 tracks`, `1,204 tracks`.
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

/// A count with thousands separators.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayerTab {
    #[default]
    Releases,
    Tracks,
    Queue,
}

impl PlayerTab {
    const ALL: [Self; 3] = [Self::Releases, Self::Tracks, Self::Queue];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Releases => "releases",
            Self::Tracks => "tracks",
            Self::Queue => "queue",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id)
    }

    pub const fn turn(self, back: bool) -> Self {
        let idx = match self {
            Self::Releases => 0,
            Self::Tracks => 1,
            Self::Queue => 2,
        };
        let n = Self::ALL.len();
        Self::ALL[(idx + if back { n - 1 } else { 1 }) % n]
    }
}

/// A queue row's identity: the track plus which occurrence of it (a track may be queued twice).
/// Unlike a position it survives other entries being added, removed or moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueKey {
    pub track_id: i64,
    pub occurrence: usize,
}

impl QueueKey {
    pub fn at(queue: &[QueueEntry], index: usize) -> Option<Self> {
        let entry = queue.get(index)?;
        let occurrence = queue[..index]
            .iter()
            .filter(|e| e.track_id == entry.track_id)
            .count();
        Some(Self {
            track_id: entry.track_id,
            occurrence,
        })
    }

    /// The position this key names now, for talking to the daemon.
    pub fn index_in(&self, queue: &[QueueEntry]) -> Option<usize> {
        queue
            .iter()
            .enumerate()
            .filter(|(_, e)| e.track_id == self.track_id)
            .nth(self.occurrence)
            .map(|(i, _)| i)
    }

    pub fn row_id(&self) -> String {
        format!("q{}.{}", self.track_id, self.occurrence)
    }

    pub fn from_row_id(id: &str) -> Option<Self> {
        let (track, occurrence) = id.strip_prefix('q')?.split_once('.')?;
        Some(Self {
            track_id: track.parse().ok()?,
            occurrence: occurrence.parse().ok()?,
        })
    }
}

/// What an action is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Release(i64),
    Track(i64),
    Queue(QueueKey),
}

impl Target {
    /// The target a table row names (`r12`, `t7`, `q7.0`).
    fn from_row_id(id: &str) -> Option<Self> {
        match id.chars().next()? {
            'r' => id[1..].parse().ok().map(Self::Release),
            't' => id[1..].parse().ok().map(Self::Track),
            'q' => QueueKey::from_row_id(id).map(Self::Queue),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Play it now, replacing the queue; on a queue entry, jump to it.
    Play,
    PlayNext,
    Append,
    Remove,
    MoveUp,
    MoveDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seek {
    By(i64),
    To(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Volume {
    By(f64),
    To(f64),
}

/// How a table is ordered. The default is the library's own order (album artist, year, album).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SortState {
    pub by: SortBy,
    pub desc: bool,
}

#[derive(Clone, Debug)]
pub enum PlayerMsg {
    /// An event nothing needs to act on.
    Noop,
    Quit,
    Tab(PlayerTab),
    SelectRelease(i64),
    SelectTrack(i64),
    SelectQueue(QueueKey),
    Move(Nav),
    Act(Act, Target),
    FocusFilter,
    Filter(FilterEdit),
    ClearFilter,
    SetIdiom(Option<Idiom>),
    Sort(PlayerTab, SortState),
    /// Load another page of the active list.
    More,
    TogglePause,
    Stop,
    Next,
    Prev,
    Seek(Seek),
    Volume(Volume),
    Shuffle,
    CycleRepeat,
    AskClear,
    ConfirmClear,
    CancelClear,
    ToggleKeys,
    Refresh,
}

impl PlayerMsg {
    /// Whether the message belongs to the filter field. Any other message takes the keys away
    /// from it.
    fn keeps_filter_focus(&self) -> bool {
        matches!(self, Self::Noop | Self::FocusFilter | Self::Filter(_))
    }
}
