//! What the player remembers between runs: the last tab and the applied query, in a small file
//! under the cache directory. Arguments given at launch win over it.

use super::PlayerTab;
use crate::query::Query;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// What `clio player` was asked for on the command line.
#[derive(Clone, Debug, Default)]
pub struct PlayerOptions {
    pub query: Option<String>,
    pub tab: Option<PlayerTab>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub tab: Option<PlayerTab>,
    #[serde(default)]
    pub query: String,
}

pub fn file(cache_dir: &Path) -> PathBuf {
    cache_dir.join("player.json")
}

/// What was saved, or nothing when the file is missing or unusable (it is only a convenience).
pub fn load(path: &Path) -> Saved {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, saved: &Saved) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string(saved).map_err(io::Error::other)?;
    fs::write(path, json)
}

impl PlayerOptions {
    /// The query and tab to start on: what the command line gave, else what was saved. A saved
    /// query that no longer parses is dropped.
    pub fn launch(self, saved: &Saved) -> (String, PlayerTab) {
        let query = self.query.unwrap_or_else(|| {
            if Query::parse(&saved.query).is_ok() {
                saved.query.clone()
            } else {
                String::new()
            }
        });
        (query, self.tab.or(saved.tab).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_arguments_win_over_what_was_saved() {
        let saved = Saved {
            tab: Some(PlayerTab::Queue),
            query: "bach".to_string(),
        };
        assert_eq!(
            PlayerOptions::default().launch(&saved),
            ("bach".to_string(), PlayerTab::Queue)
        );
        let asked = PlayerOptions {
            query: Some(String::new()),
            tab: Some(PlayerTab::Tracks),
        };
        assert_eq!(asked.launch(&saved), (String::new(), PlayerTab::Tracks));

        let stale = Saved {
            tab: None,
            query: "year:soon".to_string(),
        };
        assert_eq!(
            PlayerOptions::default().launch(&stale),
            (String::new(), PlayerTab::Releases)
        );
    }

    #[test]
    fn a_missing_or_damaged_file_is_no_state_and_a_saved_one_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir.path().join("cache"));
        assert_eq!(load(&path), Saved::default());

        let saved = Saved {
            tab: Some(PlayerTab::Tracks),
            query: "composer:bach".to_string(),
        };
        save(&path, &saved).unwrap();
        assert_eq!(load(&path), saved);

        fs::write(&path, "{ not json").unwrap();
        assert_eq!(load(&path), Saved::default());
    }
}
