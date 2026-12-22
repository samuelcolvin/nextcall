//! The configuration file, `nextcall.toml`: finding, parsing and logging it.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use crate::phonon;

/// Contents of `nextcall.toml`. Unknown keys are ignored, so an old config
/// with the retired `eleven_labs_key` still loads.
#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub ical_url: String,
    /// Phonon voice for announcements (a catalog name, e.g. "Bryony"); defaults to
    /// [`phonon::DEFAULT_VOICE`].
    pub voice: Option<String>,
    /// Force the macOS `say` command instead of Phonon.
    #[serde(default)]
    pub say: bool,
}

impl Config {
    /// The Phonon voice to speak with, or `None` to use the `say` command.
    pub fn speech_voice(&self) -> Option<&str> {
        (!self.say).then(|| self.voice.as_deref().unwrap_or(phonon::DEFAULT_VOICE))
    }
}

/// Log rendering. The calendar URL is a secret address, so only its host is shown.
impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = self.ical_url.split('/').nth(2).unwrap_or("?");
        write!(f, "ical_url: https://{host}/…, voice: ")?;
        match self.speech_voice() {
            Some(voice) => write!(f, "{voice}"),
            None => write!(f, "macOS say"),
        }
    }
}

/// The user's home directory. Errors if `HOME` isn't set.
pub fn home() -> Result<String> {
    env::var("HOME").context("Failed to get HOME environment variable")
}

/// Returns the path to the config file (nextcall.toml)
/// Checks current working directory first, then home directory
fn get_config_path() -> Result<Option<PathBuf>> {
    let cwd_config = PathBuf::from("nextcall.toml");
    if cwd_config.exists() {
        Ok(Some(cwd_config))
    } else {
        let home_config = PathBuf::from(home()?).join("nextcall.toml");
        Ok(home_config.exists().then_some(home_config))
    }
}

/// Loads the configuration from nextcall.toml
/// Returns None if the config file doesn't exist
pub fn get_config() -> Result<Option<Config>> {
    let Some(config_path) = get_config_path()? else {
        return Ok(None);
    };

    let contents = fs::read_to_string(&config_path).context("Failed to read config file")?;

    let config: Config = toml::from_str(&contents).context("Failed to parse config file")?;

    Ok(Some(config))
}
