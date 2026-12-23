//! Log-mel front-end for Cohere Transcribe 2, a port of FluidAudio's
//! `CohereMelSpectrogram` (NeMo `FilterbankFeatures`-compatible).
//!
//! The encoder was trained on exactly these features, so every constant here
//! matters: a different window, filterbank or normalisation silently degrades
//! the transcript instead of failing.

use std::f32::consts::PI;
use std::sync::Arc;

use realfft::{RealFftPlanner, RealToComplex};

/// Audio sample rate the model expects.
pub const SAMPLE_RATE: usize = 16_000;
/// FFT size: the next power of two above the 400-sample (25 ms) window.
const N_FFT: usize = 512;
const WIN_LENGTH: usize = 400;
/// 10 ms hop: one mel frame per 160 samples.
pub const HOP: usize = 160;
/// Mel bins the encoder takes.
pub const N_MELS: usize = 128;
const N_BINS: usize = N_FFT / 2 + 1;
const F_MAX: f32 = 8_000.0;
const PREEMPHASIS: f32 = 0.97;
/// 2^-24, added before the log so silent bins don't produce -inf.
const LOG_GUARD: f32 = 5.960_464_5e-8;
const CMVN_EPSILON: f32 = 1.0e-5;
/// Fixed encoder input length: 3,500 frames = 35 s.
pub const ENCODER_FRAMES: usize = 3_500;

/// Normalised log-mel features padded to the encoder's fixed input.
pub struct Mel {
    /// `[N_MELS, ENCODER_FRAMES]` row-major (mel-major), zero past `valid_frames`.
    pub data: Vec<f32>,
    /// Frames that carry audio, the encoder's `feature_length` input.
    pub valid_frames: usize,
}

/// Reusable mel extractor: holds the window, the sparse Slaney filterbank and the FFT plan.
///
/// Build once and call [`MelSpectrogram::compute`] per window; construction
/// is cheap but not free (FFT planning, filterbank).
pub struct MelSpectrogram {
    /// Symmetric Hann window zero-padded (centred) to `N_FFT`, as `torch.stft` does.
    window: Vec<f32>,
    /// Per mel bin: the first FFT bin with a non-zero weight and the weights from there.
    filters: Vec<(usize, Vec<f32>)>,
    fft: Arc<dyn RealToComplex<f32>>,
}

impl Default for MelSpectrogram {
    fn default() -> Self {
        Self::new()
    }
}

impl MelSpectrogram {
    pub fn new() -> Self {
        // Symmetric Hann (periodic=false), centred in the 512-sample FFT frame.
        let mut window = vec![0.0f32; N_FFT];
        let pad_left = (N_FFT - WIN_LENGTH) / 2;
        let denom = (WIN_LENGTH - 1) as f32;
        for n in 0..WIN_LENGTH {
            window[pad_left + n] = 0.5 * (1.0 - (2.0 * PI * n as f32 / denom).cos());
        }
        let filters = slaney_filterbank()
            .into_iter()
            .map(|row| {
                // Keep only the triangle's support: the mel matmul is then ~20x cheaper.
                let first = row.iter().position(|&w| w != 0.0).unwrap_or(0);
                let last = row.iter().rposition(|&w| w != 0.0).map_or(first, |i| i + 1);
                (first, row[first..last].to_vec())
            })
            .collect();
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(N_FFT);
        Self { window, filters, fft }
    }

    /// Features for up to 35 s of 16 kHz mono audio; longer input is truncated.
    pub fn compute(&self, audio: &[f32]) -> Mel {
        let valid_frames = audio.len() / HOP;

        // Pre-emphasis, then centre padding (n_fft / 2 zeros each side, constant mode).
        let pad = N_FFT / 2;
        let mut padded = vec![0.0f32; audio.len() + 2 * pad];
        if let Some(&first) = audio.first() {
            padded[pad] = first;
        }
        for i in 1..audio.len() {
            padded[pad + i] = audio[i] - PREEMPHASIS * audio[i - 1];
        }
        let n_frames = 1 + (padded.len() - N_FFT) / HOP;

        // Power spectrum, bin-major [N_BINS, n_frames]. realfft is unnormalised
        // like numpy/torch rfft (FluidAudio scales vDSP's 2x output by 0.5).
        let mut power = vec![0.0f32; N_BINS * n_frames];
        let mut frame_buf = vec![0.0f32; N_FFT];
        let mut spectrum = self.fft.make_output_vec();
        for frame in 0..n_frames {
            let start = frame * HOP;
            for (dst, (&x, &w)) in frame_buf
                .iter_mut()
                .zip(padded[start..start + N_FFT].iter().zip(&self.window))
            {
                *dst = x * w;
            }
            self.fft
                .process(&mut frame_buf, &mut spectrum)
                .expect("FFT buffers are sized by the plan");
            for (k, c) in spectrum.iter().enumerate() {
                power[k * n_frames + frame] = c.re * c.re + c.im * c.im;
            }
        }

        // Mel projection + natural log with the additive guard, [N_MELS, n_frames].
        let mut mel = vec![0.0f32; N_MELS * n_frames];
        for (m, (first, weights)) in self.filters.iter().enumerate() {
            let row = &mut mel[m * n_frames..(m + 1) * n_frames];
            for (j, &w) in weights.iter().enumerate() {
                let bins = &power[(first + j) * n_frames..(first + j + 1) * n_frames];
                for (acc, &p) in row.iter_mut().zip(bins) {
                    *acc += w * p;
                }
            }
            for v in row.iter_mut() {
                *v = (*v + LOG_GUARD).ln();
            }
        }

        // Per-feature CMVN (ddof = 1) over the valid frames only.
        if valid_frames > 1 {
            for m in 0..N_MELS {
                let row = &mut mel[m * n_frames..m * n_frames + valid_frames];
                let mean = row.iter().sum::<f32>() / valid_frames as f32;
                let ssq: f32 = row.iter().map(|v| (v - mean) * (v - mean)).sum();
                let mut std = (ssq / (valid_frames - 1) as f32).sqrt();
                if !std.is_finite() {
                    std = 0.0;
                }
                let denom = std + CMVN_EPSILON;
                for v in row.iter_mut() {
                    *v = (*v - mean) / denom;
                }
            }
        }

        // Copy into the fixed [N_MELS, 3500] input; frames past valid_frames stay zero.
        let keep = valid_frames.min(n_frames).min(ENCODER_FRAMES);
        let mut data = vec![0.0f32; N_MELS * ENCODER_FRAMES];
        for m in 0..N_MELS {
            data[m * ENCODER_FRAMES..m * ENCODER_FRAMES + keep]
                .copy_from_slice(&mel[m * n_frames..m * n_frames + keep]);
        }
        Mel {
            data,
            valid_frames: valid_frames.min(ENCODER_FRAMES),
        }
    }
}

/// Slaney-normalised triangular mel filterbank, `[N_MELS][N_BINS]` (librosa `htk=False, norm="slaney"`).
fn slaney_filterbank() -> Vec<Vec<f32>> {
    let fft_freqs: Vec<f32> = (0..N_BINS)
        .map(|k| SAMPLE_RATE as f32 * k as f32 / N_FFT as f32)
        .collect();
    let mel_min = hz_to_mel(0.0);
    let mel_max = hz_to_mel(F_MAX);
    let step = (mel_max - mel_min) / (N_MELS + 1) as f32;
    let hz: Vec<f32> = (0..N_MELS + 2).map(|i| mel_to_hz(mel_min + i as f32 * step)).collect();

    (0..N_MELS)
        .map(|m| {
            let (lower, center, upper) = (hz[m], hz[m + 1], hz[m + 2]);
            let left = (center - lower).max(1e-10);
            let right = (upper - center).max(1e-10);
            let enorm = 2.0 / (upper - lower).max(1e-10);
            fft_freqs
                .iter()
                .map(|&f| {
                    if f < lower || f > upper {
                        0.0
                    } else if f <= center {
                        (f - lower) / left * enorm
                    } else {
                        (upper - f) / right * enorm
                    }
                })
                .collect()
        })
        .collect()
}

const MIN_LOG_HZ: f32 = 1000.0;
const MIN_LOG_MEL: f32 = 15.0;
/// log(6.4) / 27.
const LOG_STEP: f32 = 0.068_751_777;

fn hz_to_mel(hz: f32) -> f32 {
    if hz >= MIN_LOG_HZ {
        MIN_LOG_MEL + (hz / MIN_LOG_HZ).ln() / LOG_STEP
    } else {
        hz / (200.0 / 3.0)
    }
}

fn mel_to_hz(mel: f32) -> f32 {
    if mel >= MIN_LOG_MEL {
        MIN_LOG_HZ * (LOG_STEP * (mel - MIN_LOG_MEL)).exp()
    } else {
        mel * (200.0 / 3.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_counts_and_padding() {
        let mel = MelSpectrogram::new().compute(&vec![0.01f32; SAMPLE_RATE]);
        assert_eq!(mel.valid_frames, 100);
        assert_eq!(mel.data.len(), N_MELS * ENCODER_FRAMES);
        // Frames past the valid ones are zero.
        assert!(mel.data[100..ENCODER_FRAMES].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn long_audio_is_truncated() {
        let mel = MelSpectrogram::new().compute(&vec![0.0f32; 40 * SAMPLE_RATE]);
        assert_eq!(mel.valid_frames, ENCODER_FRAMES);
    }

    #[test]
    fn filterbank_rows_are_nonempty() {
        assert!(slaney_filterbank().iter().all(|row| row.iter().any(|&w| w > 0.0)));
    }
}
