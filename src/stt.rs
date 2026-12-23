//! On-device speech-to-text: Cohere Transcribe 2 Nano on Core ML's Neural
//! Engine, called straight from Rust through `objc2` (the one exception to
//! keeping macOS calls in `src/native/`).
//!
//! A port of the single-window path of FluidAudio's `CoherePipeline`: encoder →
//! cross-attention K/V → greedy KV-cached decode, one window at a time. The model
//! gives no word timings, so callers cut the audio where they need boundaries.
//! It has no way to be given known terms either, so [`bias`] boosts them while
//! decoding.

mod bias;
mod coreml;
pub mod mel;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result as AnyhowResult, bail};
use half::f16;
use objc2::rc::{Retained, autoreleasepool};
use objc2_core_ml::{MLMultiArray, MLMultiArrayDataType};

use bias::{Bias, Boosted, extend};
use coreml::{Model, as_mut_slice, as_slice, new_array};
use mel::{ENCODER_FRAMES, HOP, MelSpectrogram, N_MELS, SAMPLE_RATE};
use tracing::warn;

/// Encoder output frames for a full 35 s window (80 ms each).
const ENCODER_SEQ: usize = 438;
const DECODER_LAYERS: usize = 4;
const KV_HEADS: usize = 4;
const HEAD_DIM: usize = 128;
/// KV-cache slots, shared by the prompt and the output tokens.
const CACHE_SLOTS: usize = 256;
const EOS: i32 = 3;
/// Additive mask value: zeroes a softmax weight while staying finite in fp16.
const MASKED: f32 = -1.0e4;
/// Windows whose peak stays below this (-60 dBFS) are skipped, as FluidAudio does,
/// so silence can't make the decoder hallucinate.
const SILENCE_PEAK: f32 = 1.0e-3;
/// Longest piece given to the model. It accepts 35 s, but fast speech can use up
/// the `CACHE_SLOTS` of output tokens before then, which would drop the end.
pub const MAX_WINDOW: usize = 25 * SAMPLE_RATE;

/// Language codes the model supports, with their prompt tokens. 21 asks the
/// model to detect the language itself.
const LANGUAGES: [(&str, i32); 15] = [
    ("auto", 21),
    ("ar", 28),
    ("de", 76),
    ("el", 77),
    ("en", 62),
    ("es", 169),
    ("fr", 69),
    ("it", 97),
    ("ja", 98),
    ("ko", 110),
    ("nl", 60),
    ("pl", 148),
    ("pt", 149),
    ("vi", 194),
    ("zh", 50),
];

/// The prompt token for a language code ("en", "auto"), or an error listing the choices.
pub fn language_token(code: &str) -> AnyhowResult<i32> {
    LANGUAGES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|&(_, token)| token)
        .with_context(|| {
            let codes: Vec<&str> = LANGUAGES.iter().map(|(c, _)| *c).collect();
            format!("unsupported language {code:?}, use one of {}", codes.join(", "))
        })
}

/// The three Core ML models plus vocabulary. Load once per call and drop it
/// afterwards: loading takes about a second, or ~16 s the first time after a
/// macOS update, while Core ML compiles for the Neural Engine.
pub struct Transcriber {
    encoder: Model,
    cross_kv: Model,
    decoder: Model,
    vocab: Vec<String>,
    mel: MelSpectrogram,
    /// Prompt token of the language to transcribe.
    language: i32,
    /// Known terms, boosted while decoding.
    bias: Bias,
}

/// Where a boost first changed a word that is not yet a term: what the decoder
/// needs to go back there and write the word again without the boost.
struct Unproven {
    step: usize,
    /// The KV cache going into that step.
    caches: Vec<Retained<MLMultiArray>>,
    /// The token fed to that step.
    fed: i32,
    /// Output tokens written before it.
    kept: usize,
    /// The word in progress before it.
    word: String,
}

impl Transcriber {
    /// Loads from the folder [`crate::models::COHERE`] downloads to. `language` is
    /// from [`language_token`]. `terms` are single words to favour where the audio
    /// nearly fits them, such as product names; see [`bias`].
    pub fn load(models: &Path, language: i32, terms: &[String]) -> AnyhowResult<Self> {
        let dir = models.join("q8");
        let vocab_json = fs::read_to_string(dir.join("vocab.json")).context("reading vocab.json")?;
        let map: HashMap<String, String> = serde_json::from_str(&vocab_json)?;
        let mut vocab = vec![String::new(); map.len()];
        for (id, piece) in map {
            let id: usize = id.parse().context("vocab.json key is not a token id")?;
            if id >= vocab.len() {
                bail!("vocab.json token id {id} out of range");
            }
            vocab[id] = piece;
        }
        Ok(Self {
            encoder: Model::load(&dir.join("cohere_encoder_v3.mlmodelc"))?,
            cross_kv: Model::load(&dir.join("cohere_cross_kv.mlmodelc"))?,
            decoder: Model::load(&dir.join("cohere_decoder_cache_external_v5_int8.mlmodelc"))?,
            vocab,
            mel: MelSpectrogram::new(),
            language,
            bias: Bias::new(terms),
        })
    }

    /// Transcribes 16 kHz mono audio of any length, cutting long audio at quiet points.
    pub fn transcribe(&self, audio: &[f32]) -> AnyhowResult<String> {
        let mut texts = Vec::new();
        for range in windows(audio) {
            let text = self.transcribe_window(&audio[range])?;
            if !text.is_empty() {
                texts.push(text);
            }
        }
        Ok(texts.join(" "))
    }

    /// Transcribes one window of up to 35 s; anything past that is ignored.
    fn transcribe_window(&self, audio: &[f32]) -> AnyhowResult<String> {
        let peak = audio.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        if audio.len() < HOP || peak < SILENCE_PEAK {
            return Ok(String::new());
        }

        autoreleasepool(|_| {
            let mel = self.mel.compute(audio);

            // Encoder: [1, 128, 3500] fp32 + valid frame count → [1, 438, 1024] fp16.
            let features = new_array(&[1, N_MELS, ENCODER_FRAMES], MLMultiArrayDataType::Float32)?;
            // SAFETY: from `new_array` with this type, and the only slice of it
            (unsafe { as_mut_slice::<f32>(&features) }).copy_from_slice(&mel.data);
            let feature_length = new_array(&[1], MLMultiArrayDataType::Int32)?;
            // SAFETY: as for `features`
            (unsafe { as_mut_slice::<i32>(&feature_length) })[0] = i32::try_from(mel.valid_frames)?;
            let encoded = self
                .encoder
                .predict(&[("input_features", &features), ("feature_length", &feature_length)])?;
            let hidden = encoded.array("hidden_states")?;

            // Cross-attention K/V for every decoder layer, computed once per window.
            let cross = self.cross_kv.predict(&[("encoder_hidden_states", &hidden)])?;
            let cross_names: Vec<String> = (0..DECODER_LAYERS)
                .flat_map(|i| [format!("cross_k_{i}"), format!("cross_v_{i}")])
                .collect();
            let cross_arrays = cross_names
                .iter()
                .map(|n| cross.array(n))
                .collect::<AnyhowResult<Vec<Retained<MLMultiArray>>>>()?;

            // start-of-transcript prompt; 221 asks for verbatim text, fillers included
            let prompt = [13764, 7, 4, 5, 221, self.language];
            let tokens = self.decode(
                &prompt,
                encoder_valid_frames(mel.valid_frames),
                &cross_names,
                &cross_arrays,
            )?;
            Ok(detokenize(&tokens, &self.vocab))
        })
    }

    /// Greedy decode with the externally held KV cache, until end-of-text or the cache is full.
    /// A word that a boost changed and that doesn't become a term is decoded again from
    /// its first boosted piece, without the boost there.
    fn decode(
        &self,
        prompt: &[i32],
        encoder_valid: usize,
        cross_names: &[String],
        cross_arrays: &[Retained<MLMultiArray>],
    ) -> AnyhowResult<Vec<i32>> {
        let input_id = new_array(&[1, 1], MLMultiArrayDataType::Int32)?;
        let position_id = new_array(&[1, 1], MLMultiArrayDataType::Int32)?;

        // Additive masks: encoder frames past the audio, and cache slots not yet written.
        let cross_mask = new_array(&[1, 1, 1, ENCODER_SEQ], MLMultiArrayDataType::Float16)?;
        // SAFETY: from `new_array` with a 16-bit type, and the only slice of it
        (unsafe { as_mut_slice::<u16>(&cross_mask) })[encoder_valid..].fill(f16::from_f32(MASKED).to_bits());
        let self_mask = new_array(&[1, 1, 1, CACHE_SLOTS], MLMultiArrayDataType::Float16)?;
        // SAFETY: as for `cross_mask`
        (unsafe { as_mut_slice::<u16>(&self_mask) }).fill(f16::from_f32(MASKED).to_bits());

        let cache_shape = [1, KV_HEADS, CACHE_SLOTS, HEAD_DIM];
        let mut caches = (0..2 * DECODER_LAYERS)
            .map(|_| new_array(&cache_shape, MLMultiArrayDataType::Float16))
            .collect::<AnyhowResult<Vec<_>>>()?;
        let cache_in: Vec<String> = (0..DECODER_LAYERS)
            .flat_map(|i| [format!("k_cache_{i}"), format!("v_cache_{i}")])
            .collect();
        let cache_out: Vec<String> = cache_in.iter().map(|n| format!("{n}_out")).collect();

        let mut output = Vec::new();
        let mut current = prompt[0];
        // the word being written, as `extend` gives it
        let mut word = String::new();
        let mut unproven: Option<Unproven> = None;
        // steps a boost was undone at, where it isn't tried again
        let mut unboosted: HashSet<usize> = HashSet::new();
        let mut step = 0;
        while step < CACHE_SLOTS {
            if step < prompt.len() {
                current = prompt[step];
            }
            // SAFETY: from `new_array` with these types; each slice is dropped at once,
            // and the model is not running
            unsafe {
                as_mut_slice::<i32>(&input_id)[0] = current;
                as_mut_slice::<i32>(&position_id)[0] = i32::try_from(step)?;
                as_mut_slice::<u16>(&self_mask)[step] = 0; // slot `step` is written this step
            }
            // kept in case this step has to be decoded again
            let before = (!self.bias.is_empty()).then(|| caches.clone());
            let boost = !unboosted.contains(&step);

            // Each step's outputs are autoreleased by Core ML: drain them per step.
            let next = autoreleasepool(|_| -> AnyhowResult<Option<(usize, usize)>> {
                let mut inputs: Vec<(&str, &MLMultiArray)> = vec![
                    ("input_id", &input_id),
                    ("position_id", &position_id),
                    ("cross_attention_mask", &cross_mask),
                    ("attention_mask", &self_mask),
                ];
                inputs.extend(cache_in.iter().map(String::as_str).zip(caches.iter().map(|c| &**c)));
                inputs.extend(
                    cross_names
                        .iter()
                        .map(String::as_str)
                        .zip(cross_arrays.iter().map(|c| &**c)),
                );
                let out = self.decoder.predict(&inputs)?;
                // The updated caches become next step's inputs (no copy: same objects).
                for (slot, name) in caches.iter_mut().zip(&cache_out) {
                    *slot = out.array(name)?;
                }
                if step + 1 < prompt.len() {
                    return Ok(None); // still feeding the prompt: logits unused
                }
                let logits = out.array("logits")?;
                // SAFETY: the decoder returns packed fp32 logits, and nothing writes to them
                let logits = unsafe { as_slice::<f32>(&logits) };
                let plain = argmax(logits);
                let token = if boost {
                    self.bias.choose(logits, &self.vocab, &word, plain)
                } else {
                    plain
                };
                Ok(Some((token, plain)))
            })?;

            if let Some((token, plain)) = next {
                let token_id = i32::try_from(token)?;
                let (after, new) = match self.vocab.get(token) {
                    Some(piece) if token_id != EOS => extend(&word, piece),
                    _ => (String::new(), true),
                };
                match self.bias.follow(&after, new, unproven.is_some(), token != plain) {
                    Boosted::Undo => {
                        if let Some(start) = unproven.take() {
                            unboosted.insert(start.step);
                            caches = start.caches;
                            current = start.fed;
                            output.truncate(start.kept);
                            word = start.word;
                            // SAFETY: as above; the slots after that step are unwritten again
                            (unsafe { as_mut_slice::<u16>(&self_mask) })[start.step + 1..]
                                .fill(f16::from_f32(MASKED).to_bits());
                            step = start.step;
                            continue;
                        }
                    }
                    Boosted::Open => {
                        if let (None, Some(caches)) = (&unproven, before) {
                            unproven = Some(Unproven {
                                step,
                                caches,
                                fed: current,
                                kept: output.len(),
                                word: word.clone(),
                            });
                        }
                    }
                    Boosted::Term => unproven = None,
                    Boosted::No => {}
                }
                if token_id == EOS {
                    return Ok(output);
                }
                word = after;
                output.push(token_id);
                current = token_id;
            }
            step += 1;
        }
        warn!("transcription window ran out of output tokens, its end may be missing");
        Ok(output)
    }
}

/// Encoder frames carrying audio: three stride-2 subsampling convolutions.
fn encoder_valid_frames(mel_frames: usize) -> usize {
    // halving and rounding up three times is the same as dividing by 8 once
    mel_frames.div_ceil(8).clamp(1, ENCODER_SEQ)
}

/// Index of the first maximum, matching `vDSP_maxvi`'s tie-breaking.
fn argmax(values: &[f32]) -> usize {
    let mut best = 0;
    for (i, &v) in values.iter().enumerate() {
        if v > values[best] {
            best = i;
        }
    }
    best
}

/// SentencePiece pieces → text: drops special tokens, decodes `<0xNN>` byte fallback, `▁` → space.
fn detokenize(tokens: &[i32], vocab: &[String]) -> String {
    let mut text = String::new();
    let mut bytes: Vec<u8> = Vec::new();
    for &id in tokens {
        let Some(piece) = usize::try_from(id).ok().and_then(|i| vocab.get(i)) else {
            continue;
        };
        if id <= 4 || piece.is_empty() || piece.starts_with("<|") {
            continue;
        }
        if let Some(b) = byte_fallback(piece) {
            bytes.push(b);
            continue;
        }
        text.push_str(&String::from_utf8_lossy(&bytes));
        bytes.clear();
        text.push_str(piece);
    }
    text.push_str(&String::from_utf8_lossy(&bytes));
    text.replace('\u{2581}', " ").trim().to_string()
}

fn byte_fallback(piece: &str) -> Option<u8> {
    let hex = piece.strip_prefix("<0x")?.strip_suffix('>')?;
    if hex.len() != 2 {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}

/// Splits audio into pieces of at most [`MAX_WINDOW`], each cut at the quietest
/// 100 ms of the last 5 s before the limit. Pieces are transcribed independently.
fn windows(audio: &[f32]) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while audio.len() - start > MAX_WINDOW {
        let limit = start + MAX_WINDOW;
        let end = quietest_cut(audio, limit - 5 * SAMPLE_RATE, limit);
        pieces.push(start..end);
        start = end;
    }
    if start < audio.len() {
        pieces.push(start..audio.len());
    }
    pieces
}

/// Start of the quietest 100 ms in `[from, to)`, the least harmful place to cut speech.
fn quietest_cut(audio: &[f32], from: usize, to: usize) -> usize {
    let window = SAMPLE_RATE / 10;
    (from..to - window)
        .step_by(window)
        .min_by(|&a, &b| {
            let energy = |i: usize| audio[i..i + window].iter().map(|x| x * x).sum::<f32>();
            energy(a).total_cmp(&energy(b))
        })
        .unwrap_or(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_frames_match_upstream_subsampling() {
        assert_eq!(encoder_valid_frames(3500), 438);
        assert_eq!(encoder_valid_frames(100), 13);
        assert_eq!(encoder_valid_frames(1), 1);
    }

    #[test]
    fn detokenize_handles_specials_bytes_and_spaces() {
        let mut vocab = vec![String::new(); 10];
        vocab[3] = "<|endoftext|>".into();
        vocab[5] = "\u{2581}Hello".into();
        vocab[6] = "\u{2581}caf".into(); // codespell:ignore caf
        vocab[7] = "<0xC3>".into();
        vocab[8] = "<0xA9>".into();
        vocab[9] = "<|en|>".into();
        assert_eq!(detokenize(&[9, 5, 6, 7, 8, 3], &vocab), "Hello café");
    }

    #[test]
    fn windows_cover_long_audio_without_gaps() {
        let audio = vec![0.1f32; 100 * SAMPLE_RATE];
        let pieces = windows(&audio);
        assert_eq!(pieces.first().unwrap().start, 0);
        assert_eq!(pieces.last().unwrap().end, audio.len());
        assert!(pieces.windows(2).all(|w| w[0].end == w[1].start));
        assert!(pieces.iter().all(|p| p.len() <= MAX_WINDOW && !p.is_empty()));
        assert_eq!(windows(&[]), [] as [Range<usize>; 0]);
    }

    #[test]
    fn languages() {
        assert_eq!(language_token("en").unwrap(), 62);
        assert!(language_token("xx").unwrap_err().to_string().contains("auto, ar"));
    }
}
