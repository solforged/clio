//! Where clio keeps its state.

use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result};

/// The data directory: `$CLIO_DATA_DIR`, else `clio` in the platform's data
/// directory.
fn data_dir() -> Result<PathBuf> {
    Ok(match env::var_os("CLIO_DATA_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => dirs::data_dir()
            .context("no data directory on this platform")?
            .join("clio"),
    })
}

/// The library database, in a data directory created on demand.
pub fn database() -> Result<PathBuf> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir.join("library.db"))
}

/// The control socket of the running player, beside its database. A client
/// looking for a player creates nothing.
pub fn socket() -> Result<PathBuf> {
    Ok(data_dir()?.join("clio.sock"))
}

/// What the player daemon had to report, beside its database.
pub fn log() -> Result<PathBuf> {
    Ok(data_dir()?.join("daemon.log"))
}

/// The key that names this player to a Sendspin server, beside the database.
pub fn player_key() -> Result<PathBuf> {
    Ok(data_dir()?.join("sendspin.key"))
}

/// The Sendspin servers this player is paired with, beside the database.
pub fn pairings() -> Result<PathBuf> {
    Ok(data_dir()?.join("sendspin.json"))
}

/// Where downloaded tracks are kept, created on demand: `cache` in
/// `$CLIO_DATA_DIR`, else `clio` in the platform's cache directory.
pub fn cache() -> Result<PathBuf> {
    let dir = match env::var_os("CLIO_DATA_DIR") {
        Some(dir) => PathBuf::from(dir).join("cache"),
        None => dirs::cache_dir()
            .context("no cache directory on this platform")?
            .join("clio"),
    };
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

/// Where music lives when no folder was ever scanned.
pub fn default_root() -> Result<PathBuf> {
    dirs::audio_dir().context("no music directory on this platform; pass one to `clio scan`")
}
