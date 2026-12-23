//! Records a call as two 16 kHz mono files on one clock: the user's microphone
//! and what the Mac plays. Capture is in `src/native/recorder.m`; this side does
//! the resampling and timing, on a thread of its own.

use anyhow::{Context, Result as AnyhowResult, bail};
use std::ffi::c_int;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::stt::mel::SAMPLE_RATE;

/// File names within a recording's folder.
pub const MICROPHONE_FILE: &str = "microphone.wav";
pub const SYSTEM_FILE: &str = "system.wav";

/// How far a track may be from where the clock says before it's corrected with
/// silence or a cut: 100 ms.
const MAX_DRIFT: u64 = SAMPLE_RATE as u64 / 10;
/// Time between writes to disk, the most a crash can lose.
const FLUSH_EVERY: Duration = Duration::from_secs(5);

type Callback = extern "C" fn(c_int, *const f32, u32, f64, f64, f64);

unsafe extern "C" {
    fn recorder_clock() -> f64;
    fn recorder_start(callback: Callback, microphone: u32) -> c_int;
    fn recorder_use_microphone(device: u32) -> bool;
    fn recorder_stop();
    fn recorder_request_permissions(callback: Callback);
    fn recorder_microphone_permission() -> c_int;
}

/// Samples from CoreAudio, on their way to the writer thread.
struct Chunk {
    track: usize,
    samples: Vec<f32>,
    /// Position on the device's own frame counter.
    sample_time: f64,
    /// The same instant on [`recorder_clock`].
    seconds: f64,
    /// The rate the device claims.
    rate: f64,
}

/// Where the callback sends samples; `None` when not recording.
static SINK: Mutex<Option<Sender<Chunk>>> = Mutex::new(None);

/// Receives samples on CoreAudio's realtime threads. It allocates and takes a
/// lock, which realtime code should avoid, but only ever for microseconds, and
/// a missed deadline here would cost us samples, not disturb the call.
extern "C" fn on_samples(track: c_int, samples: *const f32, frames: u32, sample_time: f64, seconds: f64, rate: f64) {
    // SAFETY: recorder.m passes `frames` valid samples that live through the call
    let samples = unsafe { slice::from_raw_parts(samples, frames as usize) }.to_vec();
    if let Some(sink) = &*SINK.lock().unwrap_or_else(PoisonError::into_inner) {
        // fails only while stopping
        let _ = sink.send(Chunk {
            track: usize::try_from(track).unwrap_or_default(),
            samples,
            sample_time,
            seconds,
            rate,
        });
    }
}

/// Makes macOS ask for the recording permissions now rather than during a call.
/// Blocks for a second. Must not be called while recording.
pub fn request_permissions() {
    // SAFETY: `on_samples` is valid for the life of the program
    unsafe { recorder_request_permissions(on_samples) }
}

/// Whether macOS lets the app use the microphone, or `None` if the user hasn't
/// been asked yet. There is no such question for the Mac's sound: a recording
/// that comes out silent is the only sign ([`Finished`]).
pub fn microphone_allowed() -> Option<bool> {
    // SAFETY: takes no arguments and only asks the system
    match unsafe { recorder_microphone_permission() } {
        0 => None,
        answer => Some(answer == 1),
    }
}

/// A recording in progress. Only one can exist at a time.
pub struct Recording {
    /// [`recorder_clock`] at the start of both files.
    started: f64,
    writer: JoinHandle<AnyhowResult<Finished>>,
}

/// What was recorded.
#[derive(Debug)]
pub struct Finished {
    /// The track holds nothing but zeros, which is how macOS treats an app that
    /// lacks permission. The microphone can also be muted in hardware.
    pub silent_microphone: bool,
    pub silent_system: bool,
}

impl Recording {
    /// Starts writing both files in `dir`. `microphone` is the CoreAudio device
    /// the call app uses, 0 for the default one.
    pub fn start(dir: &Path, microphone: u32) -> AnyhowResult<Self> {
        let tracks = [
            Track::create(&dir.join(MICROPHONE_FILE))?,
            Track::create(&dir.join(SYSTEM_FILE))?,
        ];
        let (sink, chunks) = channel();
        *SINK.lock().unwrap_or_else(PoisonError::into_inner) = Some(sink);
        // SAFETY: only reads the clock
        let started = unsafe { recorder_clock() };
        // SAFETY: `on_samples` is valid for the life of the program, and an unknown
        // device returns an error
        let status = unsafe { recorder_start(on_samples, microphone) };
        if status != 0 {
            *SINK.lock().unwrap_or_else(PoisonError::into_inner) = None;
            match status {
                1 => bail!("recording calls needs macOS 14.4 or later"),
                _ => bail!("macOS didn't let us record the Mac's sound"),
            }
        }
        let writer = thread::spawn(move || write_tracks(&chunks, tracks, started));
        Ok(Self { started, writer })
    }

    /// Seconds since the start of the files.
    pub fn elapsed(&self) -> f64 {
        // SAFETY: only reads the clock
        let now = unsafe { recorder_clock() };
        now - self.started
    }

    /// Follows the call app, or the user, to another microphone. Cheap when
    /// nothing changed.
    #[expect(clippy::unused_self, reason = "only valid during a recording, which `self` proves")]
    pub fn use_microphone(&self, device: u32) {
        // SAFETY: passes a number by value; an unknown device returns false
        if !unsafe { recorder_use_microphone(device) } {
            warn!("no usable microphone, recording only the other side");
        }
    }

    /// Stops and completes the files.
    pub fn stop(self) -> AnyhowResult<Finished> {
        // SAFETY: `self` proves that a recording was started, and is consumed here
        unsafe { recorder_stop() };
        // the writer ends once the channel closes
        *SINK.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.writer
            .join()
            .map_err(|_| anyhow::anyhow!("the audio writer panicked"))?
    }
}

/// The writer thread: runs until the recording stops.
fn write_tracks(chunks: &Receiver<Chunk>, mut tracks: [Track; 2], started: f64) -> AnyhowResult<Finished> {
    let mut flushed = Instant::now();
    loop {
        match chunks.recv_timeout(FLUSH_EVERY) {
            Ok(chunk) => {
                if let Some(track) = tracks.get_mut(chunk.track) {
                    let samples = track.clock.place(&chunk, chunk.seconds - started);
                    track.write(&samples)?;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if flushed.elapsed() >= FLUSH_EVERY {
            for track in &mut tracks {
                track.wav.flush()?;
            }
            flushed = Instant::now();
        }
    }
    let [microphone, system] = tracks;
    let finished = Finished {
        silent_microphone: microphone.silent,
        silent_system: system.silent,
    };
    for track in [microphone, system] {
        info!("recorded {:.0} s", track.clock.written as f64 / SAMPLE_RATE as f64);
        track.wav.finalize()?;
    }
    Ok(finished)
}

/// One output file.
struct Track {
    wav: hound::WavWriter<BufWriter<File>>,
    clock: TrackClock,
    silent: bool,
}

impl Track {
    fn create(path: &Path) -> AnyhowResult<Self> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: u32::try_from(SAMPLE_RATE)?,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let wav = hound::WavWriter::create(path, spec).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self {
            wav,
            clock: TrackClock::default(),
            silent: true,
        })
    }

    fn write(&mut self, samples: &[f32]) -> AnyhowResult<()> {
        for &sample in samples {
            self.silent &= sample == 0.0;
            #[expect(clippy::cast_possible_truncation, reason = "clamped to the range of i16")]
            self.wav.write_sample((sample.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        Ok(())
    }
}

/// Converts one device's samples to 16 kHz and puts them at the right place on
/// the recording's clock, so the two files stay in step for hours.
#[derive(Default)]
struct TrackClock {
    /// Samples produced so far.
    written: u64,
    resampler: Option<Resampler>,
    /// The rate the device claims, and the one it was measured to run at.
    claimed: f64,
    measured: f64,
    /// Frame counter and time at the start of the current rate measurement.
    anchor: (f64, f64),
    /// Frame counter expected next; a different one means a gap.
    next: f64,
}

impl TrackClock {
    /// The samples to append for a chunk that starts at `seconds`.
    fn place(&mut self, chunk: &Chunk, seconds: f64) -> Vec<f32> {
        #[expect(clippy::float_cmp, reason = "looking for any change")]
        let new_device = chunk.rate != self.claimed;
        if self.resampler.is_none() || new_device || (chunk.sample_time - self.next).abs() > 1.0 {
            // keep a measured rate through a mere gap
            if self.resampler.is_none() || new_device {
                self.claimed = chunk.rate;
                self.measured = chunk.rate;
            }
            self.resampler = Some(Resampler::new(self.measured));
            self.anchor = (chunk.sample_time, seconds);
        }
        self.next = chunk.sample_time + chunk.samples.len() as f64;
        self.measure(chunk.sample_time, seconds);

        let resampled = self
            .resampler
            .as_mut()
            .map_or_else(Vec::new, |r| r.push(&chunk.samples));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "max(0) and hours at most"
        )]
        let due = (seconds.max(0.0) * SAMPLE_RATE as f64) as u64;
        let mut out = Vec::new();
        if self.written + MAX_DRIFT < due {
            out.resize(usize::try_from(due - self.written).unwrap_or_default(), 0.0);
            out.extend(resampled);
        } else if self.written > due + MAX_DRIFT {
            out.extend(
                resampled
                    .into_iter()
                    .skip(usize::try_from(self.written - due).unwrap_or_default()),
            );
        } else {
            out = resampled;
        }
        self.written += out.len() as u64;
        out
    }

    /// Checks the rate against the clock every 2 s. After AirPods switch to their
    /// headset mode, the tap goes on claiming 48 kHz but delivers half that.
    fn measure(&mut self, sample_time: f64, seconds: f64) {
        let elapsed = seconds - self.anchor.1;
        if elapsed < 2.0 {
            return;
        }
        let rate = (sample_time - self.anchor.0) / elapsed;
        self.anchor = (sample_time, seconds);
        // small differences are clock drift, which `place` corrects
        if rate > 4000.0 && (rate / self.measured - 1.0).abs() > 0.05 {
            const STANDARD: [f64; 10] = [
                8_000.0, 16_000.0, 22_050.0, 24_000.0, 32_000.0, 44_100.0, 48_000.0, 88_200.0, 96_000.0, 192_000.0,
            ];
            let nearest = STANDARD
                .into_iter()
                .min_by(|a, b| (a - rate).abs().total_cmp(&(b - rate).abs()));
            let rate = nearest.filter(|n| (n / rate - 1.0).abs() < 0.03).unwrap_or(rate);
            warn!("audio claimed to be {} Hz is {rate:.0} Hz", self.claimed);
            self.measured = rate;
            self.resampler = Some(Resampler::new(rate));
        }
    }
}

/// Streaming windowed-sinc resampler to 16 kHz.
///
/// We record at the device's own rate because asking macOS for another would
/// change it for every app. The low-pass keeps high frequencies from aliasing.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Low-pass cutoff as a fraction of the input Nyquist frequency.
    cutoff: f64,
    /// Filter reach on each side, in input samples.
    half: usize,
    history: Vec<f32>,
    /// Position of the next output sample within `history`.
    pos: f64,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "small positive numbers"
)]
impl Resampler {
    fn new(rate: f64) -> Self {
        let step = rate / SAMPLE_RATE as f64;
        let cutoff = (1.0 / step).min(1.0) * 0.95;
        let half = (16.0 / cutoff).ceil() as usize;
        Self {
            step,
            cutoff,
            half,
            history: vec![0.0; half],
            pos: half as f64,
        }
    }

    /// Resamples a block; output lags the input by the filter's reach (about 1 ms).
    fn push(&mut self, input: &[f32]) -> Vec<f32> {
        self.history.extend_from_slice(input);
        let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 1);
        while self.pos as usize + self.half < self.history.len() {
            let centre = self.pos as usize;
            let first = centre - self.half;
            let sum: f64 = self.history[first..=centre + self.half]
                .iter()
                .enumerate()
                .map(|(i, &x)| f64::from(x) * self.weight((first + i) as f64 - self.pos))
                .sum();
            out.push(sum as f32);
            self.pos += self.step;
        }
        let done = (self.pos as usize - self.half).min(self.history.len());
        self.history.drain(..done);
        self.pos -= done as f64;
        out
    }

    /// Hann-windowed sinc at `offset` input samples from the centre.
    fn weight(&self, offset: f64) -> f64 {
        use std::f64::consts::PI;
        let reach = self.half as f64 + 1.0;
        let x = PI * offset * self.cutoff;
        let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
        self.cutoff * sinc * 0.5 * (1.0 + (PI * offset / reach).cos())
    }
}

/// Both tracks of a finished recording, padded to the same length. Copes with
/// files a crash left incomplete.
pub fn read_tracks(dir: &Path) -> AnyhowResult<(Vec<f32>, Vec<f32>)> {
    let mut microphone = read_wav(&dir.join(MICROPHONE_FILE))?;
    let mut system = read_wav(&dir.join(SYSTEM_FILE))?;
    let length = microphone.len().max(system.len());
    microphone.resize(length, 0.0);
    system.resize(length, 0.0);
    Ok((microphone, system))
}

/// Length of a recording in seconds, from the file headers alone.
pub fn recorded_seconds(dir: &Path) -> f64 {
    let length = |file: &str| {
        let reader = hound::WavReader::open(dir.join(file)).ok()?;
        Some(f64::from(reader.duration()) / f64::from(reader.spec().sample_rate))
    };
    let lengths = [MICROPHONE_FILE, SYSTEM_FILE].into_iter().filter_map(length);
    lengths.fold(0.0, f64::max)
}

/// Reads a 16 kHz, 16-bit mono WAV file.
fn read_wav(path: &PathBuf) -> AnyhowResult<Vec<f32>> {
    let mut reader = hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate as usize != SAMPLE_RATE || spec.channels != 1 || spec.bits_per_sample != 16 {
        bail!("{} isn't 16 kHz, 16-bit mono", path.display());
    }
    let samples = reader.samples::<i16>().map(|s| s.map(|s| f32::from(s) / 32768.0));
    Ok(samples.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small and positive"
    )]
    fn tone(hz: f64, rate: f64, seconds: f64) -> Vec<f32> {
        (0..(rate * seconds) as usize)
            .map(|i| (i as f64 * hz * TAU / rate).sin() as f32)
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn resampler_keeps_speech_and_removes_aliases() {
        for rate in [16_000.0, 24_000.0, 44_100.0, 48_000.0] {
            let run = |hz| -> Vec<f32> {
                let mut r = Resampler::new(rate);
                // uneven blocks, as a device may deliver
                tone(hz, rate, 1.0).chunks(511).flat_map(|b| r.push(b)).collect()
            };
            let speech = run(1_000.0);
            assert!(speech.len().abs_diff(16_000) < 40, "{rate}: {}", speech.len());
            let expected = tone(1_000.0, 16_000.0, 1.0);
            let pairs = speech[100..15_000].iter().zip(&expected[100..]);
            let error = pairs.map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(error < 0.01, "{rate}: {error}");
            if rate > 22_000.0 {
                assert!(rms(&run(10_500.0)[100..15_000]) < 0.01, "{rate}");
            }
        }
    }

    /// Feeds a clock 10 ms chunks from `from` to `to` seconds of a device that
    /// claims `claimed` Hz but runs at `real`. Returns the number of samples.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small and positive"
    )]
    fn feed(clock: &mut TrackClock, claimed: f64, real: f64, from: f64, to: f64) -> usize {
        let frames = (real / 100.0).round();
        let mut produced = 0;
        for i in 0..((to - from) * 100.0).round() as usize {
            let chunk = Chunk {
                track: 0,
                samples: vec![0.5; frames as usize],
                sample_time: from * real + i as f64 * frames,
                seconds: 0.0,
                rate: claimed,
            };
            produced += clock.place(&chunk, from + i as f64 / 100.0).len();
        }
        produced
    }

    /// A late start and a gap become silence, so the length follows the clock.
    #[test]
    fn gaps_become_silence() {
        let mut clock = TrackClock::default();
        feed(&mut clock, 48_000.0, 48_000.0, 1.0, 5.0);
        assert!(clock.written.abs_diff(80_000) < 1_000, "{}", clock.written);
        feed(&mut clock, 48_000.0, 48_000.0, 60.0, 61.0);
        assert!(clock.written.abs_diff(61 * 16_000) < 1_000, "{}", clock.written);
        // a new device with another rate
        feed(&mut clock, 24_000.0, 24_000.0, 61.0, 70.0);
        assert!(clock.written.abs_diff(70 * 16_000) < 1_000, "{}", clock.written);
    }

    /// The tap claims 48 kHz but delivers 24 kHz: noticed within a few seconds.
    #[test]
    fn wrong_rate_is_measured() {
        let mut clock = TrackClock::default();
        feed(&mut clock, 48_000.0, 24_000.0, 0.0, 10.0);
        assert!((clock.measured - 24_000.0).abs() < 1.0, "{}", clock.measured);
        // the claimed rate goes on being wrong, without being believed again
        let produced = feed(&mut clock, 48_000.0, 24_000.0, 10.0, 20.0);
        assert!(produced.abs_diff(160_000) < 2_000, "{produced}");
    }
}
