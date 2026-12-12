use crate::model::Idiom;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub track_id: i64,
    pub release_id: i64,
    pub work_id: Option<i64>,
    pub rel_path: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub idiom: Idiom,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub length_ms: u64,
    pub format: String,
    pub art_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }
}

impl fmt::Display for RepeatMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RepeatMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "all" | "queue" => Ok(Self::All),
            "one" | "track" => Ok(Self::One),
            _ => Err(format!(
                "unknown repeat mode `{s}` (expected off, all, or one)"
            )),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Queue {
    pub entries: Vec<QueueEntry>,
    pub cursor: Option<usize>,
    pub repeat: RepeatMode,
}

/// An entry taken out of the queue by [`Queue::remove`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub entry: QueueEntry,
    /// The entry was the current one, so whatever was loaded for it must be replaced.
    /// `Queue::cursor` already names the entry that followed it, if any.
    pub was_current: bool,
}

impl Queue {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn current(&self) -> Option<&QueueEntry> {
        self.cursor.and_then(|idx| self.entries.get(idx))
    }

    pub fn replace(&mut self, entries: Vec<QueueEntry>) {
        self.cursor = (!entries.is_empty()).then_some(0);
        self.entries = entries;
    }

    pub fn append(&mut self, entries: Vec<QueueEntry>) {
        let was_empty = self.entries.is_empty();
        self.entries.extend(entries);
        if was_empty && !self.entries.is_empty() {
            self.cursor = Some(0);
        }
    }

    pub fn insert_next(&mut self, entries: Vec<QueueEntry>) {
        if entries.is_empty() {
            return;
        }
        match self.cursor {
            Some(idx) if idx < self.entries.len() => {
                let insert_at = idx + 1;
                self.entries.splice(insert_at..insert_at, entries);
            }
            _ => {
                self.append(entries);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.cursor = None;
    }

    pub fn advance(&mut self, automatic_eof: bool) -> Option<usize> {
        if self.entries.is_empty() {
            self.cursor = None;
            return None;
        }
        let next = match self.cursor {
            None => Some(0),
            Some(idx) => {
                if automatic_eof && self.repeat == RepeatMode::One {
                    Some(idx)
                } else if idx + 1 < self.entries.len() {
                    Some(idx + 1)
                } else if self.repeat == RepeatMode::All {
                    Some(0)
                } else {
                    None
                }
            }
        };
        if next.is_some() {
            self.cursor = next;
        }
        next
    }

    pub fn retreat(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            self.cursor = None;
            return None;
        }
        let prev = match self.cursor {
            None => Some(0),
            Some(0) => {
                if self.repeat == RepeatMode::All {
                    Some(self.entries.len() - 1)
                } else {
                    Some(0)
                }
            }
            Some(idx) => Some(idx - 1),
        };
        self.cursor = prev;
        prev
    }

    pub fn jump(&mut self, index: usize) -> Option<&QueueEntry> {
        if index < self.entries.len() {
            self.cursor = Some(index);
            self.entries.get(index)
        } else {
            None
        }
    }

    /// Takes the entry at `index` out of the queue, or `None` past the end.
    ///
    /// An entry before the cursor shifts it back so it keeps naming the same entry. Removing the
    /// current entry hands the cursor to the entry that followed it: the one now at `index`, else
    /// the first when the whole queue repeats, else none (the queue has run out).
    pub fn remove(&mut self, index: usize) -> Option<Removed> {
        if index >= self.entries.len() {
            return None;
        }
        let entry = self.entries.remove(index);
        let mut was_current = false;
        match self.cursor {
            Some(cur) if cur == index => {
                was_current = true;
                self.cursor = if index < self.entries.len() {
                    Some(index)
                } else if self.repeat == RepeatMode::All && !self.entries.is_empty() {
                    Some(0)
                } else {
                    None
                };
            }
            Some(cur) if index < cur => self.cursor = Some(cur - 1),
            _ => {}
        }
        Some(Removed { entry, was_current })
    }

    /// Moves the entry at `from` so it ends up at `to`, keeping the cursor on the same entry.
    /// Returns false, changing nothing, when either position is past the end.
    pub fn move_entry(&mut self, from: usize, to: usize) -> bool {
        let len = self.entries.len();
        if from >= len || to >= len {
            return false;
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        self.cursor = self.cursor.map(|cur| {
            if cur == from {
                to
            } else if from < cur && cur <= to {
                cur - 1
            } else if to <= cur && cur < from {
                cur + 1
            } else {
                cur
            }
        });
        true
    }

    /// Shuffles queue items while keeping contiguous movements of the same `(release_id, work_id)`
    /// together as atomic blocks. When a track is active, its block stays pinned at the front.
    pub fn shuffle_work_aware(&mut self, seed: u64) {
        if self.entries.len() <= 1 {
            return;
        }

        let mut blocks: Vec<Vec<QueueEntry>> = Vec::new();
        let mut active_block_idx: Option<usize> = None;
        let mut active_offset_in_block = 0usize;

        for (idx, entry) in self.entries.drain(..).enumerate() {
            let joins_prev = blocks.last().and_then(|b| b.last()).is_some_and(|prev| {
                entry.work_id.is_some()
                    && prev.work_id == entry.work_id
                    && prev.release_id == entry.release_id
            });
            if joins_prev {
                let block_idx = blocks.len() - 1;
                let offset = blocks[block_idx].len();
                blocks[block_idx].push(entry);
                if self.cursor == Some(idx) {
                    active_block_idx = Some(block_idx);
                    active_offset_in_block = offset;
                }
            } else {
                let block_idx = blocks.len();
                blocks.push(vec![entry]);
                if self.cursor == Some(idx) {
                    active_block_idx = Some(block_idx);
                    active_offset_in_block = 0;
                }
            }
        }

        let pinned = active_block_idx.map(|i| blocks.remove(i));
        fisher_yates(&mut blocks, seed);

        if let Some(first) = pinned {
            self.entries.extend(first);
            self.cursor = Some(active_offset_in_block);
        } else {
            self.cursor = (!blocks.is_empty()).then_some(0);
        }
        for block in blocks {
            self.entries.extend(block);
        }
    }
}

fn fisher_yates<T>(items: &mut [T], seed: u64) {
    let mut state = if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    };
    for i in (1..items.len()).rev() {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let r = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let j = (r as usize) % (i + 1);
        items.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, release_id: i64, work_id: Option<i64>, title: &str) -> QueueEntry {
        QueueEntry {
            track_id: id,
            release_id,
            work_id,
            rel_path: format!("{id}.flac"),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album_artist: "Artist".to_string(),
            album: "Album".to_string(),
            idiom: Idiom::Classical,
            disc_number: Some(1),
            track_number: Some(id as u32),
            length_ms: 120_000,
            format: "flac".to_string(),
            art_path: None,
        }
    }

    #[test]
    fn shuffle_never_splits_movements_of_a_work() {
        let mut q = Queue::default();
        q.replace(vec![
            entry(1, 10, Some(99), "BWV 988: Aria"),
            entry(2, 10, Some(99), "BWV 988: Var 1"),
            entry(3, 10, Some(99), "BWV 988: Var 2"),
            entry(4, 20, None, "Standalone A"),
            entry(5, 30, Some(77), "Sonata I"),
            entry(6, 30, Some(77), "Sonata II"),
            entry(7, 40, None, "Standalone B"),
        ]);
        // Pin cursor at track 4 (Standalone A) and shuffle repeatedly across seeds.
        q.jump(3);
        for seed in 1..25 {
            q.shuffle_work_aware(seed);
            assert_eq!(q.current().unwrap().track_id, 4);
            // Movements 1,2,3 must remain contiguous in exact order; same for 5,6.
            let ids: Vec<i64> = q.entries.iter().map(|e| e.track_id).collect();
            let pos1 = ids.iter().position(|&id| id == 1).unwrap();
            assert_eq!(&ids[pos1..pos1 + 3], &[1, 2, 3]);
            let pos5 = ids.iter().position(|&id| id == 5).unwrap();
            assert_eq!(&ids[pos5..pos5 + 2], &[5, 6]);
        }
    }

    fn queue_of(len: i64, cursor: usize) -> Queue {
        let mut q = Queue::default();
        q.replace(
            (1..=len)
                .map(|id| entry(id, 1, None, &format!("Track {id}")))
                .collect(),
        );
        q.jump(cursor);
        q
    }

    fn current_id(q: &Queue) -> Option<i64> {
        q.current().map(|e| e.track_id)
    }

    #[test]
    fn removing_around_the_cursor_keeps_the_current_entry() {
        let mut q = queue_of(4, 2);
        let before = q.remove(0).unwrap();
        assert!(!before.was_current);
        assert_eq!((q.cursor, current_id(&q)), (Some(1), Some(3)));

        assert!(!q.remove(2).unwrap().was_current);
        assert_eq!((q.cursor, current_id(&q)), (Some(1), Some(3)));

        assert!(q.remove(9).is_none());
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn removing_the_current_entry_hands_over_to_its_successor_or_runs_out() {
        let mut q = queue_of(4, 1);
        let gone = q.remove(1).unwrap();
        assert!(gone.was_current);
        assert_eq!(gone.entry.track_id, 2);
        assert_eq!((q.cursor, current_id(&q)), (Some(1), Some(3)));

        let mut q = queue_of(3, 2);
        assert!(q.remove(2).unwrap().was_current);
        assert_eq!(q.cursor, None);

        let mut q = queue_of(3, 2);
        q.repeat = RepeatMode::All;
        assert!(q.remove(2).unwrap().was_current);
        assert_eq!((q.cursor, current_id(&q)), (Some(0), Some(1)));

        let mut q = queue_of(1, 0);
        q.repeat = RepeatMode::All;
        assert!(q.remove(0).unwrap().was_current);
        assert_eq!(q.cursor, None);
    }

    #[test]
    fn moving_an_entry_keeps_the_cursor_on_the_same_entry() {
        let len = 5;
        for cursor in 0..len as usize {
            for from in 0..len as usize {
                for to in 0..len as usize {
                    let mut q = queue_of(len, cursor);
                    let playing = current_id(&q);
                    assert!(q.move_entry(from, to));
                    assert_eq!(q.entries[to].track_id, from as i64 + 1);
                    assert_eq!(
                        current_id(&q),
                        playing,
                        "move {from}->{to}, cursor {cursor}"
                    );
                }
            }
        }

        let mut q = queue_of(3, 1);
        assert!(!q.move_entry(1, 3));
        assert!(!q.move_entry(3, 0));
        assert_eq!(
            q.entries.iter().map(|e| e.track_id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn repeat_modes_control_advance_and_retreat() {
        let mut q = Queue::default();
        q.replace(vec![entry(1, 1, None, "A"), entry(2, 1, None, "B")]);
        assert_eq!(q.advance(true), Some(1));
        assert_eq!(q.advance(true), None); // Repeat::Off stops at end

        q.repeat = RepeatMode::One;
        assert_eq!(q.advance(true), Some(1)); // Automatic EOF repeats current track

        q.repeat = RepeatMode::All;
        assert_eq!(q.advance(true), Some(0)); // Wraps around
        assert_eq!(q.retreat(), Some(1)); // Wraps backward
    }
}
