//! Local text-to-speech with Kokoro-82M (int8 ONNX export) on ONNX Runtime.
//!
//! The model (~92 MB) and voice (~0.5 MB) are downloaded once to
//! `~/Library/Caches/nextcall/kokoro/` by [`prefetch`]; until they're present
//! [`synthesize`] errors, and callers fall back to the macOS `say` command.
use any_tts::models::kokoro::phonemizer::{language_from_voice, phonemize};
use anyhow::{Context, Result as AnyhowResult, bail};
use ort::session::Session;
use ort::value::Tensor;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, info};

use crate::config;

/// Voice used when `nextcall.toml` doesn't set one: British male.
pub const DEFAULT_VOICE: &str = "bm_daniel";

/// Output sample rate of the model, mono.
pub const SAMPLE_RATE: u32 = 24_000;

/// Hugging Face repo with the ONNX exports, pinned to a commit so a model
/// update upstream can never change (or break) what's already cached.
const REPO: &str = "onnx-community/Kokoro-82M-v1.0-ONNX";
const REVISION: &str = "1939ad2a8e416c0acfeecc08a694d14ef25f2231";

/// The int8-quantised model: 92 MB, ~430 MB resident while loaded, about
/// 0.4s of synthesis per second of speech on an M-series CPU.
const MODEL_FILE: &str = "model_quantized.onnx";

/// Width of one style vector in a voice pack.
const STYLE_DIM: usize = 256;

/// Kokoro's context limit in phoneme tokens, excluding the two pad tokens.
const MAX_TOKENS: usize = 510;

/// Phoneme symbol -> token id, copied from `hexgrad/Kokoro-82M`'s config.json
/// (it's tiny and never changes for v1.0, so it's embedded, not downloaded).
static VOCAB: LazyLock<HashMap<String, u32>> =
    LazyLock::new(|| serde_json::from_str(include_str!("kokoro_vocab.json")).expect("embedded vocab is valid JSON"));

/// Held while downloading, so the startup prefetch and a retry triggered by an
/// alert never download the same files concurrently.
static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());

/// Synthesises `text` with `voice` (e.g. "bm_daniel"), returning mono f32
/// samples at [`SAMPLE_RATE`]. Loads the model per call (~0.2s) and drops it
/// afterwards, so its memory is only held while speaking; the phonemizer's
/// dictionaries (~130 MB) stay resident after first use. Blocks for ~1-2s.
/// If the files aren't downloaded yet this errors and starts [`prefetch`].
pub fn synthesize(text: &str, voice: &str) -> AnyhowResult<Vec<f32>> {
    let dir = cache_dir()?;
    let (model_path, voice_path) = (dir.join(MODEL_FILE), voice_file(&dir, voice));
    if !model_path.exists() || !voice_path.exists() {
        prefetch(voice);
        bail!("Kokoro model not downloaded yet");
    }

    let start = Instant::now();
    let ids = token_ids(text, voice)?;
    let style = style_vector(&voice_path, ids.len())?;
    // Kokoro expects a pad token (0) either side of the phonemes.
    let mut input_ids = Vec::with_capacity(ids.len() + 2);
    input_ids.push(0);
    input_ids.extend(ids);
    input_ids.push(0);

    let mut session = Session::builder()?
        .commit_from_file(&model_path)
        .with_context(|| format!("loading {}", model_path.display()))?;
    // Inputs are positional: input_ids [1, n] i64, style [1, 256] f32, speed [1] f32.
    let outputs = session.run(ort::inputs![
        Tensor::<i64>::from_array(([1usize, input_ids.len()], input_ids))?,
        Tensor::<f32>::from_array(([1usize, STYLE_DIM], style))?,
        Tensor::<f32>::from_array(([1usize], vec![1.0f32]))?,
    ])?;
    let (_, audio) = outputs[0].try_extract_tensor::<f32>()?;
    info!(
        "synthesised {:.1}s of speech in {:.2?}",
        audio.len() as f32 / SAMPLE_RATE as f32,
        start.elapsed()
    );
    Ok(audio.to_vec())
}

/// Downloads the model and `voice` in a background thread if they aren't
/// cached yet. Called at startup so the first alert can already use Kokoro;
/// safe to call repeatedly (a download already in progress is not repeated).
pub fn prefetch(voice: &str) {
    let voice = voice.to_owned();
    std::thread::spawn(move || {
        // a download is already running: it will fetch the same files
        let Ok(_guard) = DOWNLOAD_LOCK.try_lock() else { return };
        if let Err(err) = download_missing(&voice) {
            error!("Kokoro download failed, using `say` until it succeeds: {err:#}");
        }
    });
}

/// Fetches whichever of the model and voice files aren't in the cache yet.
fn download_missing(voice: &str) -> AnyhowResult<()> {
    let dir = cache_dir()?;
    fs::create_dir_all(&dir)?;
    let model_path = dir.join(MODEL_FILE);
    if !model_path.exists() {
        download(&format!("onnx/{MODEL_FILE}"), &model_path)?;
    }
    let voice_path = voice_file(&dir, voice);
    if !voice_path.exists() {
        // the sanitised file name, so the URL can't be steered either
        let name = voice_path.file_name().unwrap_or_default().to_string_lossy();
        download(&format!("voices/{name}"), &voice_path)?;
    }
    Ok(())
}

/// Downloads `file` from [`REPO`] at [`REVISION`] to `dest`, via a `.part`
/// file renamed on success, so an interrupted download never looks complete.
/// Anonymous on purpose: a stale HF token in the user's environment would 401.
fn download(file: &str, dest: &Path) -> AnyhowResult<()> {
    let url = format!("https://huggingface.co/{REPO}/resolve/{REVISION}/{file}");
    info!("downloading {url}");
    let start = Instant::now();
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()?;
    let mut response = client.get(&url).send()?.error_for_status()?;
    let part = dest.with_extension("part");
    let mut out = fs::File::create(&part)?;
    let bytes = response.copy_to(&mut out)?;
    drop(out);
    fs::rename(&part, dest)?;
    info!(
        "downloaded {file}: {:.1} MB in {:.1?}",
        bytes as f64 / 1e6,
        start.elapsed()
    );
    Ok(())
}

/// Where the model files live; a cache dir, so macOS may purge it (we'd
/// just download again).
fn cache_dir() -> AnyhowResult<PathBuf> {
    Ok(PathBuf::from(config::home()?).join("Library/Caches/nextcall/kokoro"))
}

/// Path of a voice pack in the cache. The voice name comes from config, so
/// path separators are rejected rather than letting it escape the cache dir.
fn voice_file(dir: &Path, voice: &str) -> PathBuf {
    dir.join(format!("{}.bin", voice.replace(['/', '\\', '.'], "_")))
}

/// Phonemises `text` in the voice's language (from its first letter: "b" is
/// British English) and maps phonemes to token ids, truncated to the model's
/// context limit — far beyond any calendar title.
fn token_ids(text: &str, voice: &str) -> AnyhowResult<Vec<i64>> {
    let phonemes = phonemize(text, language_from_voice(voice), &VOCAB)?;
    Ok(phonemes
        .chars()
        .filter_map(|c| VOCAB.get(c.encode_utf8(&mut [0; 4]) as &str).map(|&id| i64::from(id)))
        .take(MAX_TOKENS)
        .collect())
}

/// Reads the style vector for an utterance of `n_tokens` phonemes from a
/// voice pack: raw little-endian f32 `[510, 256]`, one row per length.
fn style_vector(voice_path: &Path, n_tokens: usize) -> AnyhowResult<Vec<f32>> {
    let bytes = fs::read(voice_path).with_context(|| format!("reading {}", voice_path.display()))?;
    let rows = bytes.len() / (STYLE_DIM * 4);
    if rows == 0 {
        bail!("voice pack {} is empty or truncated", voice_path.display());
    }
    let row = n_tokens.min(rows - 1);
    Ok(bytes[row * STYLE_DIM * 4..(row + 1) * STYLE_DIM * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{MAX_TOKENS, VOCAB, token_ids, voice_file};
    use std::path::Path;

    /// The embedded vocab parses and covers the British phonemizer's output.
    #[test]
    fn token_ids_british() {
        assert_eq!(VOCAB.len(), 114);
        let ids = token_ids(r#"Your call "Alice and Bob 1 to 1" is starting now."#, "bm_daniel").unwrap();
        assert!(ids.len() > 20, "{ids:?}");
        assert!(ids.iter().all(|&id| id > 0));
    }

    /// Long input is truncated to the model's context rather than failing.
    #[test]
    fn token_ids_truncated() {
        let ids = token_ids(&"engineering sync ".repeat(100), "bm_daniel").unwrap();
        assert_eq!(ids.len(), MAX_TOKENS);
    }

    /// A voice name from config can't point outside the cache dir.
    #[test]
    fn voice_file_sanitised() {
        let dir = Path::new("/cache");
        assert_eq!(voice_file(dir, "bm_daniel"), Path::new("/cache/bm_daniel.bin"));
        assert_eq!(voice_file(dir, "../../etc/x"), Path::new("/cache/______etc_x.bin"));
    }
}
