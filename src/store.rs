//! nextcall's own files: `~/Library/Application Support/nextcall/`, holding menu
//! settings, the short-title cache and call recordings. Not a cache folder,
//! because macOS may empty those and recordings can't be recreated.

use anyhow::{Context, Result as AnyhowResult};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::error;

use crate::config;

/// The folder itself, created if missing.
pub fn dir() -> AnyhowResult<PathBuf> {
    let dir = PathBuf::from(config::home()?).join("Library/Application Support/nextcall");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Reads a JSON file, or `None` if it's missing or unreadable (logged): these
/// files are only preferences and caches, so starting fresh is always safe.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text)
        .inspect_err(|e| error!("ignoring unreadable {}: {e}", path.display()))
        .ok()
}

/// Writes a JSON file via a temporary one, so a crash never leaves half a file.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> AnyhowResult<()> {
    let part = path.with_extension("part");
    fs::write(&part, serde_json::to_vec_pretty(value)?).with_context(|| format!("writing {}", part.display()))?;
    fs::rename(&part, path).with_context(|| format!("writing {}", path.display()))
}

/// Menu switches, remembered across restarts. `None` until first used.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// "Transcribe calls"; overrides `transcripts.enabled` from the config.
    pub transcribe: Option<bool>,
    /// "Show title in menu bar"; shown by default.
    pub show_title: Option<bool>,
    /// Whether macOS has been asked for the recording permissions, which it
    /// should be once at startup rather than in the middle of the first call.
    pub asked_permissions: bool,
}

impl Settings {
    fn path() -> AnyhowResult<PathBuf> {
        Ok(dir()?.join("settings.json"))
    }

    /// The saved settings, or the defaults.
    pub fn load() -> Self {
        Self::path().ok().and_then(|p| read_json(&p)).unwrap_or_default()
    }

    /// Saves the settings. A failure is only logged: the switch still works
    /// until the app quits.
    pub fn save(&self) {
        if let Err(err) = Self::path().and_then(|p| write_json(&p, self)) {
            error!("saving settings failed: {err:#}");
        }
    }
}
