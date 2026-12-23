//! The configuration file, `nextcall.toml`: finding, parsing and logging it.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use crate::gemini::Gemini;
use crate::{phonon, stt};

/// Contents of `nextcall.toml`. Unknown keys are ignored, so an old config
/// with the retired `eleven_labs_key` still loads. Holds secrets: log it with
/// `Display`, which hides them, never `Debug` (deliberately not derived).
#[derive(Deserialize, Clone)]
pub struct Config {
    pub ical_url: String,
    /// Phonon voice for announcements (a catalog name, e.g. "Bryony"); defaults to
    /// [`phonon::DEFAULT_VOICE`].
    pub voice: Option<String>,
    /// Force the macOS `say` command instead of Phonon.
    #[serde(default)]
    pub say: bool,
    /// The user's name in transcripts, also used to recognise their own tile in
    /// a call window. "Me" when unset.
    pub my_name: Option<String>,
    /// Call transcripts; the feature is off without this section.
    pub transcripts: Option<TranscriptsConfig>,
    /// Gemini, for summaries and short titles; both are skipped without it.
    pub gemini: Option<GeminiConfig>,
    #[serde(default)]
    pub speakers: SpeakersConfig,
}

/// The `[transcripts]` section.
#[derive(Deserialize, Clone)]
pub struct TranscriptsConfig {
    /// Local git repo the Markdown files are committed to; `~/` is expanded.
    repo: String,
    /// Whether calls are transcribed before the menu switch has ever been used.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Days to keep a call's audio after its transcript is saved.
    #[serde(default = "default_keep_audio_days")]
    pub keep_audio_days: u32,
    /// Spoken language: a code from [`stt::language_token`], or "auto".
    #[serde(default = "default_language")]
    pub language: String,
}

/// The `[gemini]` section. Vertex is used when `vertex_project` is set.
#[derive(Deserialize, Clone)]
pub struct GeminiConfig {
    /// Writes summaries. Must support thinking levels, i.e. Gemini 3 or later.
    #[serde(default = "default_model")]
    pub model: String,
    /// Shortens titles for the menu bar; the same requirement applies.
    #[serde(default = "default_title_model")]
    pub title_model: String,
    /// Falls back to the `GEMINI_API_KEY` environment variable, which an app
    /// opened from Finder doesn't see.
    pub api_key: Option<String>,
    pub vertex_project: Option<String>,
    #[serde(default = "default_location")]
    pub vertex_location: String,
}

/// The `[speakers]` section: names inside call apps that change without notice.
#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct SpeakersConfig {
    /// CSS classes Google Meet puts on the tile of whoever is speaking.
    pub meet_speaking_classes: Vec<String>,
}

impl Default for SpeakersConfig {
    /// The class seen in October 2026 (Yogurt). An older one, `kssMZb`, is now on
    /// every tile whether or not anyone is talking.
    fn default() -> Self {
        Self {
            meet_speaking_classes: vec!["v5h6Xc".to_owned()],
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_keep_audio_days() -> u32 {
    7
}

fn default_language() -> String {
    "en".to_owned()
}

/// Ranked first for summarising transcripts by https://pydantic.dev/models/select
/// in December 2026.
fn default_model() -> String {
    "gemini-4-argon".to_owned()
}

/// The same selector's choice for shortening titles, at a fifth of the price.
fn default_title_model() -> String {
    "gemini-3.8-flash".to_owned()
}

fn default_location() -> String {
    "global".to_owned()
}

impl TranscriptsConfig {
    /// The repo path with a leading `~/` expanded.
    pub fn repo(&self) -> Result<PathBuf> {
        Ok(match self.repo.strip_prefix("~/") {
            Some(rest) => PathBuf::from(home()?).join(rest),
            None => PathBuf::from(&self.repo),
        })
    }
}

impl Config {
    /// The Phonon voice to speak with, or `None` to use the `say` command.
    pub fn speech_voice(&self) -> Option<&str> {
        (!self.say).then(|| self.voice.as_deref().unwrap_or(phonon::DEFAULT_VOICE))
    }

    /// The speaker label for the user's own side of a call.
    pub fn my_label(&self) -> &str {
        self.my_name.as_deref().unwrap_or("Me")
    }

    /// Catches mistakes at startup that would otherwise only show after a call.
    fn validate(&self) -> Result<()> {
        if let Some(transcripts) = &self.transcripts {
            stt::language_token(&transcripts.language).context("transcripts.language")?;
            let repo = transcripts.repo()?;
            // .git is a file rather than a folder in worktrees and submodules
            anyhow::ensure!(
                repo.join(".git").exists(),
                "transcripts.repo: {} is not a git repo",
                repo.display()
            );
        }
        Ok(())
    }
}

/// Log rendering. The calendar URL is a secret address, so only its host is
/// shown, and the Gemini key not at all.
impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = self.ical_url.split('/').nth(2).unwrap_or("?");
        write!(f, "ical_url: https://{host}/…, voice: ")?;
        match self.speech_voice() {
            Some(voice) => write!(f, "{voice}")?,
            None => write!(f, "macOS say")?,
        }
        match &self.transcripts {
            Some(t) => write!(f, ", transcripts: {}", t.repo)?,
            None => write!(f, ", transcripts: off")?,
        }
        match &self.gemini {
            Some(g) if g.vertex_project.is_some() => write!(f, ", gemini: {} on Vertex", g.model),
            Some(g) if Gemini::from_config(g).is_none() => write!(f, ", gemini: no API key, so no summaries"),
            Some(g) => write!(f, ", gemini: {}", g.model),
            None => write!(f, ", gemini: off"),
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
    config.validate().context("Invalid config file")?;

    Ok(Some(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config from before transcripts existed still loads, with the feature off.
    #[test]
    fn old_config_loads() {
        let config: Config = toml::from_str("ical_url = 'https://x.test/secret'\neleven_labs_key = 'k'").unwrap();
        assert!(config.transcripts.is_none() && config.gemini.is_none());
        assert_eq!(config.my_label(), "Me");
        assert_eq!(config.speakers.meet_speaking_classes, ["v5h6Xc"]);
    }

    /// Every new section, with defaults filled in and no secret in the log line.
    #[test]
    fn full_config() {
        let config: Config = toml::from_str(
            "ical_url = 'https://x.test/secret'\nmy_name = 'Ana'\n[transcripts]\nrepo = '~/notes'\n\
             [gemini]\napi_key = 'sesame'\ntitle_model = 'custom'\n[speakers]\nmeet_speaking_classes = ['abc']",
        )
        .unwrap();
        let transcripts = config.transcripts.as_ref().unwrap();
        assert!(transcripts.enabled);
        assert_eq!(transcripts.keep_audio_days, 7);
        assert!(transcripts.repo().unwrap().is_absolute());
        let gemini = config.gemini.as_ref().unwrap();
        assert_eq!(
            (gemini.model.as_str(), gemini.title_model.as_str()),
            ("gemini-4-argon", "custom")
        );
        assert_eq!(config.speakers.meet_speaking_classes, ["abc"]);
        let shown = config.to_string();
        assert!(!shown.contains("secret") && !shown.contains("sesame"), "{shown}");
    }
}
