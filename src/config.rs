use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found: {0}")]
    MissingExplicitPath(PathBuf),
    #[error("failed to read config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("could not determine platform directories for clio")]
    NoProjectDirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PathPreset {
    #[default]
    Simple,
    NasDepth5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    #[default]
    Reflink,
    Copy,
    Move,
    InPlace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackBackendKind {
    #[default]
    Mpv,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRule {
    /// Query condition for this rule; `None` matches as the default fallback.
    pub when: Option<String>,
    pub template: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    pub root: PathBuf,
    pub preset: PathPreset,
    pub asciify_paths: bool,
    pub per_disc_numbering: bool,
    pub art_filename: String,
    pub embed_art: bool,
    pub clutter: Vec<String>,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        let root = UserDirs::new()
            .and_then(|u| u.audio_dir().map(Path::to_path_buf))
            .or_else(|| UserDirs::new().map(|u| u.home_dir().join("Music")))
            .unwrap_or_else(|| PathBuf::from("Music"));
        Self {
            root,
            preset: PathPreset::Simple,
            asciify_paths: false,
            per_disc_numbering: true,
            art_filename: "cover".to_string(),
            embed_art: true,
            clutter: vec![
                ".DS_Store".to_string(),
                "Thumbs.db".to_string(),
                "Thumbs.DB".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportConfig {
    pub mode: ImportMode,
    pub auto_apply_threshold: f64,
    pub languages: Vec<String>,
    pub fingerprint: bool,
    pub fetch_art: bool,
    pub acoustid_api_key: Option<String>,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            mode: ImportMode::Reflink,
            auto_apply_threshold: 0.92,
            languages: vec!["en".to_string()],
            fingerprint: true,
            fetch_art: true,
            acoustid_api_key: None,
        }
    }
}

impl ImportConfig {
    pub fn resolved_acoustid_key(&self) -> Option<String> {
        self.acoustid_api_key
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("CLIO_ACOUSTID_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("ACOUSTID_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackConfig {
    pub backend: PlaybackBackendKind,
    pub mpris: bool,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            backend: PlaybackBackendKind::Mpv,
            mpris: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub library: LibraryConfig,
    pub import: ImportConfig,
    pub playback: PlaybackConfig,
    /// Ordered custom path rules evaluated before the active preset's rules.
    pub paths: Vec<PathRule>,
    /// Lifecycle hook commands keyed by event (`post_import`, `post_organize`, `post_retag`).
    pub hooks: BTreeMap<String, Vec<String>>,
}

impl Config {
    pub fn effective_path_rules(&self) -> Vec<PathRule> {
        let mut rules = self.paths.clone();
        rules.extend(preset_rules(self.library.preset));
        rules
    }
}

pub fn preset_rules(preset: PathPreset) -> Vec<PathRule> {
    match preset {
        PathPreset::Simple => vec![
            PathRule {
                when: Some("idiom:single".to_string()),
                template: "{artist}/Singles/{title}".to_string(),
            },
            PathRule {
                when: Some("idiom:compilation".to_string()),
                template: "Compilations/{year} - {album}{unique}/{disc_track} - {title}"
                    .to_string(),
            },
            PathRule {
                when: Some("idiom:score albumartist:\"Various Artists\"".to_string()),
                template: "Soundtracks/{year} - {album}{unique}/{disc_track} - {title}".to_string(),
            },
            PathRule {
                when: None,
                template: "{album_artist}/{year} - {album}{unique}/{disc_track} - {title}"
                    .to_string(),
            },
        ],
        PathPreset::NasDepth5 => vec![
            PathRule {
                when: Some("idiom:single".to_string()),
                template: "Artists/{alpha_bucket(artist)}/{artist}/Singles/{title}".to_string(),
            },
            PathRule {
                when: Some("soundtrack:game".to_string()),
                template: "Soundtracks/Games/{alpha_bucket(album)}/{album}{unique}/{track} {title}"
                    .to_string(),
            },
            PathRule {
                when: Some("soundtrack:score".to_string()),
                template:
                    "Soundtracks/Scores/{alpha_bucket(album)}/{album}{unique}/{track} {title}"
                        .to_string(),
            },
            PathRule {
                when: Some("idiom:score".to_string()),
                template:
                    "Soundtracks/Scores/{alpha_bucket(album)}/{album}{unique}/{track} {title}"
                        .to_string(),
            },
            PathRule {
                when: None,
                template:
                    "Artists/{alpha_bucket(album_artist)}/{album_artist}/{album}{unique}/{track} {title}"
                        .to_string(),
            },
        ],
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub database_file: PathBuf,
    pub cache_dir: PathBuf,
    pub socket_path: PathBuf,
}

impl AppPaths {
    pub fn resolve(
        config_override: Option<&Path>,
        db_override: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let dirs =
            ProjectDirs::from("io", "solforged", "clio").ok_or(ConfigError::NoProjectDirs)?;
        let config_file = match config_override {
            Some(path) => path.to_path_buf(),
            None => std::env::var_os("CLIO_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| dirs.config_dir().join("config.toml")),
        };
        let database_file = match db_override {
            Some(path) => path.to_path_buf(),
            None => std::env::var_os("CLIO_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|| dirs.data_local_dir().join("library.db")),
        };
        let cache_dir = dirs.cache_dir().to_path_buf();
        let socket_path = std::env::var_os("CLIO_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs.runtime_dir()
                    .or_else(|| dirs.state_dir())
                    .unwrap_or_else(|| dirs.data_local_dir())
                    .join("clio.sock")
            });
        Ok(Self {
            config_file,
            database_file,
            cache_dir,
            socket_path,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadedConfig {
    pub paths: AppPaths,
    pub config: Config,
    pub from_file: bool,
}

impl LoadedConfig {
    pub fn load(
        config_override: Option<&Path>,
        db_override: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let paths = AppPaths::resolve(config_override, db_override)?;
        if !paths.config_file.exists() {
            if config_override.is_some() {
                return Err(ConfigError::MissingExplicitPath(paths.config_file));
            }
            return Ok(Self {
                paths,
                config: Config::default(),
                from_file: false,
            });
        }

        let raw = fs::read_to_string(&paths.config_file).map_err(|source| ConfigError::Read {
            path: paths.config_file.clone(),
            source,
        })?;
        let config: Config = toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: paths.config_file.clone(),
            source,
        })?;
        Ok(Self {
            paths,
            config,
            from_file: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nas_depth5_toml_and_expands_rules() {
        let raw = r#"
[library]
root = "/Volumes/Data/Media/Music"
preset = "nas-depth5"
asciify_paths = true

[import]
mode = "reflink"
auto_apply_threshold = 0.95
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.library.preset, PathPreset::NasDepth5);
        assert!(cfg.library.asciify_paths);
        assert_eq!(cfg.import.mode, ImportMode::Reflink);

        let rules = cfg.effective_path_rules();
        assert!(
            rules
                .iter()
                .any(|r| r.when.as_deref() == Some("soundtrack:game")
                    && r.template.starts_with("Soundtracks/Games/"))
        );
        assert!(rules.last().unwrap().when.is_none());
    }

    #[test]
    fn missing_explicit_config_returns_error() {
        let missing = Path::new("/tmp/clio-definitely-does-not-exist-config.toml");
        let err = LoadedConfig::load(Some(missing), None).unwrap_err();
        assert!(matches!(err, ConfigError::MissingExplicitPath(_)));
    }
}
