//! Local text-to-speech with Gradium's Phonon 31m on its pure-Rust `ptts` runtime.
//!
//! The model (~65 MB, q8) and voice (~0.3 MB) are downloaded once, checked
//! against compiled-in SHA-256s, to `~/Library/Caches/nextcall/phonon/` by
//! [`prefetch`]; until they're present [`synthesize`] errors, and callers fall
//! back to the macOS `say` command.
use anyhow::{Context, Result as AnyhowResult, anyhow, bail};
use ptts::checkpoint::{Checkpoint, ResolveOptions};
use ptts::preprocess::{Lang, Normalize};
use ptts::synth::{DeviceKind, Quant, SpeechOptions};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::Instant;
use tracing::{error, info};

use crate::{config, models};

/// Voice used when `nextcall.toml` doesn't set one: a young British voice
/// (the same default as `sayn`).
pub const DEFAULT_VOICE: &str = "Freya";

/// Output sample rate of the model, mono.
pub const SAMPLE_RATE: u32 = 24_000;

/// Hugging Face repo with the checkpoint, pinned to a commit so a model update
/// upstream can never change (or break) what's already cached.
const REPO: &str = "gradium/phonon-31m-en";
const REVISION: &str = "92741c5b07d085ff840e26fea8ce43110b87852f";

/// Repo holding the voice files the embedded catalog lists, pinned likewise;
/// must match the embedded `voices.jsonl`.
const VOICES_REPO: &str = "gradium/phonon-voices";
const VOICES_REVISION: &str = "da6c9ec0d47be8df5c87c730a3aa97187f3229c3";

/// The int8 weights: 65 MB, the smallest that sounds right (q4k is 55 MB).
const QUANT: Quant = Quant::Q80;
const WEIGHTS_FILE: &str = "model.q8.gguf";

/// Checkpoint files needed besides the weights.
const CHECKPOINT_FILES: [&str; 3] = ["config.json", "tokenizer.json", WEIGHTS_FILE];

/// Held while downloading, so the startup prefetch and a retry triggered by an
/// alert never download the same files concurrently.
static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());

/// One voice of Gradium's catalog; only the fields we use.
#[derive(Debug, Deserialize)]
struct Voice {
    name: String,
    /// Path of the voice file in [`VOICES_REPO`].
    filename: String,
}

/// Gradium's voice catalog (`voices.jsonl` from [`VOICES_REPO`], copied from
/// `sayn`), embedded so voice names resolve offline and files are checksummed.
static VOICES: LazyLock<Vec<Voice>> = LazyLock::new(|| {
    include_str!("voices.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("embedded voices.jsonl is valid"))
        .collect()
});

/// Synthesises `text` with `voice` (a catalog name, e.g. "Freya", any case),
/// returning mono f32 samples at [`SAMPLE_RATE`]. Loads the model per call
/// (well under a second) and drops it afterwards, so its memory is only held
/// while speaking. If the files aren't downloaded yet this errors and starts
/// [`prefetch`]; an unknown voice errors too (callers fall back to `say`).
pub fn synthesize(text: &str, voice: &str) -> AnyhowResult<Vec<f32>> {
    let (dir, voice_path) = (model_dir()?, voice_path(voice)?);
    let missing = CHECKPOINT_FILES.iter().any(|f| !dir.join(f).exists());
    if missing || !voice_path.exists() {
        prefetch(voice);
        bail!("Phonon model not downloaded yet");
    }

    let start = Instant::now();
    let checkpoint = Checkpoint::resolve(
        &dir,
        ResolveOptions {
            quant: QUANT,
            weights: Some(WEIGHTS_FILE),
        },
    )
    .with_context(|| format!("loading {}", dir.display()))?;
    // ptts folds characters the model never saw and spells out symbols
    let synth = checkpoint
        .builder(Normalize::for_lang(Lang::En))
        .device(DeviceKind::Cpu)
        .add_voice("voice", &voice_path)
        .voice("voice")
        .build()
        .context("loading the Phonon model")?;
    let samples = synth.session_default(&SpeechOptions::default())?.say(text)?;
    info!(
        "synthesised {:.1}s of speech in {:.2?}",
        samples.len() as f32 / SAMPLE_RATE as f32,
        start.elapsed()
    );
    Ok(samples)
}

/// The catalog spelling of `voice` (e.g. "freya" → "Freya") if it and the
/// model are downloaded, i.e. [`synthesize`] should work; `None` means speech
/// would fall back to `say`. Used to describe the engine in the audio check.
pub fn ready_voice(voice: &str) -> Option<&'static str> {
    let name = find_voice(voice).ok()?.name.as_str();
    let dir = model_dir().ok()?;
    let downloaded = CHECKPOINT_FILES.iter().all(|f| dir.join(f).exists());
    (downloaded && voice_path(voice).ok()?.exists()).then_some(name)
}

/// Downloads the model and `voice` in a background thread if they aren't
/// cached yet. Called at startup so the first alert can already use Phonon;
/// safe to call repeatedly (a download already in progress is not repeated).
pub fn prefetch(voice: &str) {
    let voice = voice.to_owned();
    thread::spawn(move || {
        // a download is already running: it will fetch the same files
        let Ok(_guard) = DOWNLOAD_LOCK.try_lock() else { return };
        if let Err(err) = download_missing(&voice) {
            error!("Phonon download failed, using `say` until it succeeds: {err:#}");
        }
    });
}

/// Fetches whichever of the checkpoint files and the voice aren't cached yet.
fn download_missing(voice: &str) -> AnyhowResult<()> {
    let dir = model_dir()?;
    for file in CHECKPOINT_FILES {
        models::fetch(REPO, REVISION, file, &dir.join(file))?;
    }
    models::fetch(
        VOICES_REPO,
        VOICES_REVISION,
        &find_voice(voice)?.filename,
        &voice_path(voice)?,
    )
}

/// The catalog voice called `name`, ignoring case.
fn find_voice(name: &str) -> AnyhowResult<&'static Voice> {
    VOICES
        .iter()
        .find(|v| v.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow!("unknown Phonon voice {name:?}"))
}

/// Where the model files live, per pinned revision; a cache dir, so macOS may
/// purge it (we'd just download again).
fn cache_dir() -> AnyhowResult<PathBuf> {
    Ok(PathBuf::from(config::home()?).join("Library/Caches/nextcall/phonon"))
}

/// The pinned checkpoint's directory in the cache.
fn model_dir() -> AnyhowResult<PathBuf> {
    Ok(cache_dir()?.join(REPO.replace('/', "--")).join(REVISION))
}

/// Local path of `voice`'s file. Only catalog names resolve, so a voice from
/// config can never point outside the cache dir.
fn voice_path(voice: &str) -> AnyhowResult<PathBuf> {
    let dir = cache_dir()?.join(VOICES_REPO.replace('/', "--")).join(VOICES_REVISION);
    Ok(dir.join(&find_voice(voice)?.filename))
}

#[cfg(test)]
mod tests {
    use super::{CHECKPOINT_FILES, DEFAULT_VOICE, REPO, VOICES, find_voice};
    use crate::models::CHECKSUMS;

    /// Every catalog voice and every checkpoint file we fetch has a checksum.
    #[test]
    fn checksums_cover_downloads() {
        assert_eq!(VOICES.len(), 102);
        for voice in VOICES.iter() {
            let key = format!("gradium/phonon-voices/{}", voice.filename);
            assert!(CHECKSUMS.contains_key(key.as_str()), "{}", voice.name);
        }
        for file in CHECKPOINT_FILES {
            assert!(CHECKSUMS.contains_key(format!("{REPO}/{file}").as_str()), "{file}");
        }
        assert!(CHECKSUMS.values().all(|sha| sha.len() == 64));
    }

    /// Voice lookup ignores case; the default voice exists; unknown names
    /// (including path-like ones from config) don't resolve.
    #[test]
    fn voices() {
        assert!(find_voice(DEFAULT_VOICE).is_ok());
        assert_eq!(find_voice("freya").unwrap().name, "Freya");
        assert!(find_voice("bm_daniel").is_err());
        assert!(find_voice("../../etc/passwd").is_err());
    }
}
