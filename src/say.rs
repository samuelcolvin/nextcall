//! Speaks announcements with Phonon or the macOS `say` command, after rewriting
//! calendar shorthand that voices mispronounce.

use anyhow::Result as AnyhowResult;
use regex::Regex;
use rodio::buffer::SamplesBuffer;
use rodio::{OutputStreamBuilder, Sink};
use std::borrow::Cow;
use std::process::Command;
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;
use tracing::{error, info};

use crate::{activity, phonon, power};

/// How often playback checks call activity so an announcement is cut short the
/// moment the user joins the call — long titles must not talk over a live
/// meeting. Each check enumerates devices, so don't poll much faster.
const ACTIVITY_POLL: Duration = Duration::from_millis(500);

/// Whether speech should stop (or never start): the user joined the call, or
/// the system is asleep — playback must never run during a dark wake, nor be
/// left paused to resume, hours stale, when the lid next opens.
fn should_stop() -> bool {
    activity::in_call() || power::asleep()
}

/// Rewrite rules making calendar-title shorthand pronounceable, applied in
/// order (`w/` must precede the bare-slash rule). Spoken text only — the
/// notification and tray keep the literal title.
#[expect(clippy::unwrap_used, reason = "constant patterns, which the tests compile")]
static TTS_RULES: LazyLock<[(Regex, &'static str); 9]> = LazyLock::new(|| {
    [
        // strip quotes: the spoken message wraps the summary in its own
        (Regex::new(r#"["“”]"#).unwrap(), ""),
        // "1:1" / "1-1" / "2:1" -> "1 to 1" etc; the boundaries keep clock
        // times like "9:05" or "10:30" untouched
        (Regex::new(r"\b(\d)[:-](\d)\b").unwrap(), "$1 to $2"),
        // "121 Bob" -> "one to one Bob"
        (Regex::new(r"\b121\b").unwrap(), "one to one"),
        // "Alice <> Bob" / "Acme <-> Dave" -> "and"
        (Regex::new(r"\s*<-?>\s*").unwrap(), " and "),
        // "w/Eve" -> "with Eve"
        (Regex::new(r"(?i)\bw/\s*").unwrap(), "with "),
        // "Alice / Bob", "Alice // Bob" -> "and"; requires a letter on
        // both sides so dates ("7/29") and times stay untouched
        (Regex::new(r"(?i)([a-z)])\s*//?\s*([a-z(])").unwrap(), "$1 and $2"),
        // "Sync | Monthly" -> a comma pause
        (Regex::new(r"\s*\|\s*").unwrap(), ", "),
        // names TTS voices mispronounce, respelled by ear (originally for Kokoro)
        (Regex::new(r"(?i)\blogfire\b").unwrap(), "log fire"),
        (Regex::new(r"(?i)\bpydantic\b").unwrap(), "pie dantic"),
    ]
});

/// Rewrites an event summary so Phonon (and `say`) pronounce common
/// calendar shorthand sensibly, e.g. "Alice/Bob 1:1" -> "Alice and Bob
/// 1 to 1". See [`TTS_RULES`] for the full list.
pub fn tts_friendly(summary: &str) -> String {
    let mut text = summary.to_string();
    for (regex, replacement) in TTS_RULES.iter() {
        if let Cow::Owned(replaced) = regex.replace_all(&text, *replacement) {
            text = replaced;
        }
    }
    text
}

/// Speaks `text` with the Phonon `voice` (see [`phonon`]), or the macOS `say`
/// command when `voice` is `None` or local synthesis fails. Blocks until
/// playback finishes — or is cut short because the camera or mic came on (the
/// user joined the call) or the system went to sleep. Does nothing while the
/// system is asleep (e.g. a Power Nap dark wake).
pub fn say(text: &str, voice: Option<&str>) -> AnyhowResult<()> {
    if power::asleep() {
        info!("system asleep, skipping speech");
        return Ok(());
    }
    match voice {
        Some(voice) => say_phonon(text, voice),
        None => say_builtin(text),
    }
}

/// Phonon TTS played through rodio; falls back to [`say_builtin`] if synthesis
/// fails (including before the model has downloaded). Playback stops early
/// once [`should_stop`] says so.
fn say_phonon(text: &str, voice: &str) -> AnyhowResult<()> {
    let samples = match phonon::synthesize(text, voice) {
        Ok(samples) => samples,
        Err(err) => {
            error!("Phonon TTS failed, falling back to built-in: {err:#}");
            return say_builtin(text);
        }
    };
    // synthesis takes up to a second: the user may have joined meanwhile
    if should_stop() {
        return Ok(());
    }

    let mut stream_handle = OutputStreamBuilder::open_default_stream()?;
    stream_handle.log_on_drop(false);
    let sink = Sink::connect_new(stream_handle.mixer());
    sink.append(SamplesBuffer::new(1, phonon::SAMPLE_RATE, samples));

    // Play the audio, cutting it short if the user joins the call or the
    // system sleeps.
    while !sink.empty() {
        if should_stop() {
            sink.stop();
            break;
        }
        thread::sleep(ACTIVITY_POLL);
    }
    Ok(())
}

/// Built-in fallback via the macOS `say` command; the process is killed if
/// [`should_stop`] fires mid-utterance (call joined, or system sleeping).
fn say_builtin(text: &str) -> AnyhowResult<()> {
    let mut child = Command::new("say").arg(text).spawn()?;
    while child.try_wait()?.is_none() {
        if should_stop() {
            let _ = child.kill();
            // Reap the killed process so it doesn't linger as a zombie.
            let _ = child.wait();
            break;
        }
        thread::sleep(ACTIVITY_POLL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::tts_friendly;

    /// One case per rewrite rule, using calendar-shaped titles.
    #[test]
    fn tts_friendly_rules() {
        // digit:digit, and slash between names
        assert_eq!(tts_friendly("Alice/Bob 1:1"), "Alice and Bob 1 to 1");
        assert_eq!(tts_friendly("2:1 - Charlie : Alice"), "2 to 1 - Charlie : Alice");
        assert_eq!(tts_friendly("Alice / Bob 1-1"), "Alice and Bob 1 to 1");
        // bare 121
        assert_eq!(tts_friendly("121 Bob M"), "one to one Bob M");
        // <> and <->, chained
        assert_eq!(tts_friendly("Alice <> Bob <> Charlie"), "Alice and Bob and Charlie");
        assert_eq!(tts_friendly("Acme <-> Dave"), "Acme and Dave");
        // w/ must win over the bare-slash rule
        assert_eq!(tts_friendly("Coffee w/Eve"), "Coffee with Eve");
        // double slash, and parens adjacent to a slash
        assert_eq!(tts_friendly("Alice // Bob"), "Alice and Bob");
        assert_eq!(tts_friendly("(F2F) / Acme"), "(F2F) and Acme");
        // pipe becomes a pause
        assert_eq!(tts_friendly("Zoom: Acme Sync | Monthly"), "Zoom: Acme Sync, Monthly");
        // respelled names, any case, whole words only
        assert_eq!(tts_friendly("Logfire roadmap"), "log fire roadmap");
        assert_eq!(tts_friendly("Acme <> PYDANTIC AI"), "Acme and pie dantic AI");
        assert_eq!(tts_friendly("pydantic-ai sync"), "pie dantic-ai sync");
        assert_eq!(tts_friendly("Logfires"), "Logfires");
        // straight and curly quotes are stripped (the message adds its own)
        assert_eq!(
            tts_friendly(r#"“Vibes” review with "the team""#),
            "Vibes review with the team"
        );
    }

    /// Clock times, dates and ampersands must pass through unchanged.
    #[test]
    fn tts_friendly_untouched() {
        assert_eq!(tts_friendly("9:05pm BA Flight"), "9:05pm BA Flight");
        assert_eq!(tts_friendly("10:30 am BST"), "10:30 am BST");
        assert_eq!(tts_friendly("Dryrun for 7/29 workshop"), "Dryrun for 7/29 workshop");
        assert_eq!(tts_friendly("Monthly Sales Q&A"), "Monthly Sales Q&A");
        assert_eq!(tts_friendly("Engineering Sync"), "Engineering Sync");
    }
}
