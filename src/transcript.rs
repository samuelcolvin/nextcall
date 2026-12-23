//! Turns a finished recording into who said what.
//!
//! The model gives no word timings, so the audio is first cut into turns by
//! voice, and each turn is transcribed on its own.

use anyhow::{Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sonora_aec3::block::Block;
use sonora_aec3::block_processor::BlockProcessor;
use sonora_aec3::common::BLOCK_SIZE;
use sonora_aec3::config::EchoCanceller3Config;
use speakrs::{ExecutionMode, OwnedDiarizationPipeline};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;
use tracing::info;

use crate::audio;
use crate::config::Config;
use crate::glossary::Glossary;
use crate::models;
use crate::sessions::WINDOWS_FILE;
use crate::speakers::{self, Program, Timeline, read_log};
#[cfg(test)]
use crate::stt::MAX_WINDOW;
use crate::stt::mel::SAMPLE_RATE;
use crate::stt::{Transcriber, language_token};

/// Turns of one voice closer than this are joined, in seconds. Longer pieces
/// give the speech model more context: on five test calls 3 s corrected three
/// names that 1 s got wrong, with the same number of words.
const JOIN_GAP: f64 = 3.0;
/// Longest turn made by joining. With [`PADDING`] at both ends it still fits in
/// [`MAX_WINDOW`], so it is transcribed in one piece. Longer speech is cut.
const MAX_JOINED: f64 = 24.5;
/// Added at both ends of a turn, where neighbours allow, so no word is clipped.
const PADDING: f64 = 0.15;
/// Shorter turns are dropped: coughs, clicks, and a lone "yeah" or "okay",
/// which the notes don't need.
const MIN_TURN: f64 = 0.5;

/// A finished transcript, saved beside the audio so a failed summary doesn't
/// mean transcribing again.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub lines: Vec<Line>,
    /// Everyone but the user whom the call app showed, talking or not.
    pub participants: Vec<String>,
}

/// Something said, without interruption, by one person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    /// Seconds since the start of the recording.
    pub start: f64,
    pub end: f64,
    /// A name, or "Unknown 1" and so on.
    pub speaker: String,
    pub text: String,
}

/// Whether a speaker label stands for an unnamed voice.
pub fn is_unknown(speaker: &str) -> bool {
    speaker
        .strip_prefix("Unknown ")
        .is_some_and(|n| n.parse::<u32>().is_ok())
}

/// A stretch of one voice, in seconds.
#[derive(Debug, Clone, PartialEq)]
struct Turn {
    voice: String,
    start: f64,
    end: f64,
}

/// Transcribes the recording in `dir`. `program` is the bundle ID of the call app,
/// and `invited` the calendar's attendees. Takes about a minute per hour of
/// call, plus the model downloads the first time. The words of `glossary` are
/// favoured, and spelled as it has them.
pub fn transcribe(
    dir: &Path,
    program: &str,
    invited: &[String],
    config: &Config,
    glossary: &Glossary,
) -> AnyhowResult<Transcript> {
    let started = Instant::now();
    let speakrs = models::SPEAKRS.ensure().context("downloading the voice models")?;
    let cohere = models::COHERE.ensure().context("downloading the speech model")?;
    let timeline = read_timeline(dir, program, config);

    let (microphone, system) = audio::read_tracks(dir)?;
    let mut microphone = remove_echo(&microphone, &system);
    silence(&mut microphone, &timeline.muted());

    let mut voices = OwnedDiarizationPipeline::from_dir(speakrs, ExecutionMode::CoreMl)?;
    let mut theirs = find_turns(&mut voices, &system)?;
    // voices near the user's microphone are all taken to be the user
    let mut mine = find_turns(&mut voices, &microphone)?;
    for turn in &mut mine {
        "me".clone_into(&mut turn.voice);
    }
    drop(voices);
    // after leaving there is only the app's own sound, which can pass for speech
    if let Some(left) = timeline.left() {
        theirs.retain(|turn| f64::midpoint(turn.start, turn.end) < left);
        mine.retain(|turn| f64::midpoint(turn.start, turn.end) < left);
    }

    let language = config.transcripts.as_ref().map_or("en", |t| t.language.as_str());
    let transcriber = Transcriber::load(&cohere, language_token(language)?, &glossary.boosted())?;
    let casing = glossary.casing();
    let seconds = microphone.len() as f64 / SAMPLE_RATE as f64;
    let run = |turns: Vec<Turn>, audio: &[f32]| -> AnyhowResult<Vec<(Turn, String)>> {
        let mut out = Vec::new();
        for turn in tidy(turns, seconds) {
            let text = transcriber.transcribe(&audio[samples(turn.start, audio)..samples(turn.end, audio)])?;
            let text = casing.fix(&text);
            if text.chars().any(char::is_alphanumeric) {
                out.push((turn, text));
            }
        }
        Ok(out)
    };
    let theirs = run(theirs, &system)?;
    let mine = without_echoes(run(mine, &microphone)?, &theirs);

    let names = name_voices(&timeline, &theirs, invited, config.my_name.as_deref());
    let mut lines: Vec<Line> = theirs
        .into_iter()
        .map(|(turn, text)| (names[&turn.voice].clone(), turn, text))
        .chain(
            mine.into_iter()
                .map(|(turn, text)| (config.my_label().to_owned(), turn, text)),
        )
        .map(|(speaker, turn, text)| Line {
            start: turn.start,
            end: turn.end,
            speaker,
            text,
        })
        .collect();
    lines.sort_by(|a, b| a.start.total_cmp(&b.start));
    info!(
        "transcribed {:.0} min of call in {:.0?}",
        seconds / 60.0,
        started.elapsed()
    );
    Ok(Transcript {
        lines: join_lines(lines),
        participants: timeline.others(),
    })
}

/// The call window's log, interpreted. Empty if there is none, because
/// Accessibility wasn't allowed.
fn read_timeline(dir: &Path, program: &str, config: &Config) -> Timeline {
    let my_name = config.my_name.clone();
    let readings = Program::from_bundle(program).and_then(|program| {
        let read = |windows: &_| program.read(windows, &config.speakers, my_name.as_deref());
        read_log(&dir.join(WINDOWS_FILE), read)
            .inspect_err(|err| info!("no call window log: {err:#}"))
            .ok()
    });
    Timeline::new(readings.unwrap_or_default(), my_name)
}

/// Removes the other side's voices from the microphone, for calls without
/// headphones, using WebRTC's echo canceller.
fn remove_echo(microphone: &[f32], system: &[f32]) -> Vec<f32> {
    /// Range of the 16-bit samples the canceller expects as floats.
    const SCALE: f32 = 32768.0;
    /// The Mac's sound is played to the canceller this much early (48 ms),
    /// because small clock errors must not make an echo precede its sound.
    const LEAD: usize = 12 * BLOCK_SIZE;
    let mut processor = BlockProcessor::new(&EchoCanceller3Config::default(), SAMPLE_RATE, 1, 1);
    let mut played = Block::new(1, 1);
    let mut block = Block::new(1, 1);
    let mut out = Vec::with_capacity(microphone.len());
    for start in (0..microphone.len()).step_by(BLOCK_SIZE) {
        let fill = |block: &mut Block, audio: &[f32], from: usize| {
            for (i, sample) in block.view_mut(0, 0).iter_mut().enumerate() {
                *sample = audio.get(from + i).copied().unwrap_or(0.0) * SCALE;
            }
        };
        fill(&mut played, system, start + LEAD);
        fill(&mut block, microphone, start);
        processor.buffer_render(&played);
        processor.process_capture(false, false, None, &mut block);
        out.extend(block.view(0, 0).iter().map(|s| s / SCALE));
    }
    out.truncate(microphone.len());
    out
}

/// Zeroes `audio` during `spans`, given in seconds.
fn silence(audio: &mut [f32], spans: &[(f64, f64)]) {
    for (start, end) in spans {
        let range = samples(*start, audio)..samples(*end, audio);
        audio[range].fill(0.0);
    }
}

/// The index of a time within `audio`, limited to its length.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "limited to the length"
)]
fn samples(seconds: f64, audio: &[f32]) -> usize {
    ((seconds.max(0.0) * SAMPLE_RATE as f64) as usize).min(audio.len())
}

/// Separates the voices in `audio` into turns that don't overlap.
fn find_turns(voices: &mut OwnedDiarizationPipeline, audio: &[f32]) -> AnyhowResult<Vec<Turn>> {
    // nothing to separate, and no need to wait for it: also a denied permission
    if audio.iter().all(|s| s.abs() < 1e-4) {
        return Ok(Vec::new());
    }
    let result = voices.run(audio).context("separating voices")?;
    let turns = result.exclusive_segments.into_iter().map(|segment| Turn {
        voice: segment.speaker,
        start: segment.start,
        end: segment.end,
    });
    Ok(turns.collect())
}

/// Joins a voice's turns across short pauses, drops tiny ones, and widens the
/// rest a little without overlapping. `length` is that of the audio.
fn tidy(mut turns: Vec<Turn>, length: f64) -> Vec<Turn> {
    turns.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut joined: Vec<Turn> = Vec::new();
    for turn in turns {
        match joined.last_mut() {
            Some(last)
                if last.voice == turn.voice
                    && turn.start - last.end < JOIN_GAP
                    && turn.end - last.start <= MAX_JOINED =>
            {
                last.end = turn.end;
            }
            _ => joined.push(turn),
        }
    }
    joined.retain(|turn| turn.end - turn.start >= MIN_TURN);
    let edges: Vec<(f64, f64)> = joined.iter().map(|t| (t.start, t.end)).collect();
    for (i, turn) in joined.iter_mut().enumerate() {
        // up to halfway into the gap to each neighbour
        let before = if i == 0 {
            0.0
        } else {
            edges[i - 1].1.midpoint(turn.start)
        };
        let after = edges.get(i + 1).map_or(length, |next| next.0.midpoint(turn.end));
        turn.start = (turn.start - PADDING).max(before.min(turn.start));
        turn.end = (turn.end + PADDING).min(after.max(turn.end));
    }
    joined
}

/// Drops lines of the user's that repeat what the other side was saying at that
/// moment: echo that survived [`remove_echo`].
fn without_echoes(mine: Vec<(Turn, String)>, theirs: &[(Turn, String)]) -> Vec<(Turn, String)> {
    let words = |text: &str| -> Vec<String> {
        let words = text.split(|c: char| !c.is_alphanumeric() && c != '\'');
        words.filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    let is_echo = |(turn, text): &(Turn, String)| {
        let nearby = theirs
            .iter()
            .filter(|(t, _)| t.start < turn.end + 0.5 && turn.start < t.end + 0.5);
        let heard: Vec<String> = nearby.flat_map(|(_, text)| words(text)).collect();
        let said = words(text);
        // a short "yes, sure" can be said by both
        said.len() >= 3 && said.iter().filter(|w| heard.contains(w)).count() * 10 >= said.len() * 8
    };
    mine.into_iter().filter(|line| !is_echo(line)).collect()
}

/// A label for every voice on the other side: the name the call app gives it,
/// the only other person invited, or "Unknown 1" and so on, by first turn.
fn name_voices(
    timeline: &Timeline,
    theirs: &[(Turn, String)],
    invited: &[String],
    my_name: Option<&str>,
) -> BTreeMap<String, String> {
    let turns: Vec<(&str, f64, f64)> = theirs.iter().map(|(t, _)| (t.voice.as_str(), t.start, t.end)).collect();
    let named = timeline.name_voices(&turns);
    // only trusted when the app showed nobody, as it knows who really came
    let others = my_name.and_then(|me| speakers::without_me(invited, me));
    let only_invited = match others.as_deref() {
        Some([only]) if timeline.others().is_empty() => Some((*only).clone()),
        _ => None,
    };
    let mut labels = BTreeMap::new();
    let mut unknown = 0;
    for (voice, ..) in turns {
        if !labels.contains_key(voice) {
            let name = named.get(voice).cloned().or_else(|| only_invited.clone());
            let label = name.unwrap_or_else(|| {
                unknown += 1;
                format!("Unknown {unknown}")
            });
            labels.insert(voice.to_owned(), label);
        }
    }
    labels
}

/// Joins consecutive lines by the same speaker into paragraphs, starting a new
/// one after a pause of 10 s or beyond about 600 characters.
pub fn join_lines(lines: Vec<Line>) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for line in lines {
        match out.last_mut() {
            Some(last) if last.speaker == line.speaker && line.start - last.end < 10.0 && last.text.len() < 600 => {
                last.text.push(' ');
                last.text.push_str(&line.text);
                last.end = last.end.max(line.end);
            }
            _ => out.push(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(voice: &str, start: f64, end: f64) -> Turn {
        Turn {
            voice: voice.to_owned(),
            start,
            end,
        }
    }

    #[test]
    fn tidy_turns() {
        let turns = vec![
            turn("a", 0.05, 2.0),
            turn("a", 2.5, 4.0),
            turn("b", 4.1, 6.0),
            turn("c", 6.5, 6.6), // too short
            turn("a", 8.0, 9.95),
        ];
        let tidied = tidy(turns, 10.0);
        let voices: Vec<&str> = tidied.iter().map(|t| t.voice.as_str()).collect();
        assert_eq!(voices, ["a", "b", "a"]);
        let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} != {b}");
        close(tidied[0].start, 0.0);
        // only half the 0.1 s gap to the next turn is available
        close(tidied[0].end, 4.05);
        close(tidied[1].start, 4.05);
        close(tidied[1].end, 6.15);
        close(tidied[2].end, 10.0);
    }

    /// A turn joined up to the limit and then padded is still one window for
    /// the speech model, which would otherwise cut it in two.
    #[test]
    fn joined_turns_fit_one_window() {
        let joined = tidy(vec![turn("a", 5.0, 17.0), turn("a", 17.5, 29.5)], 100.0);
        assert_eq!(joined.len(), 1);
        assert!((joined[0].end - joined[0].start) * SAMPLE_RATE as f64 <= MAX_WINDOW as f64);
        // half a second more and the two stay apart
        assert_eq!(tidy(vec![turn("a", 5.0, 17.0), turn("a", 17.5, 30.0)], 100.0).len(), 2);
    }

    /// One voice's turns are joined across a pause of under 3 s, and a turn of
    /// under half a second is dropped.
    #[test]
    fn pauses_and_short_turns() {
        let joined = tidy(vec![turn("a", 0.0, 2.0), turn("a", 4.9, 6.0)], 10.0);
        assert_eq!(joined.len(), 1);
        let apart = tidy(vec![turn("a", 0.0, 2.0), turn("a", 5.1, 6.0)], 10.0);
        assert_eq!(apart.len(), 2);
        let short = tidy(
            vec![turn("a", 0.0, 2.0), turn("b", 2.2, 2.6), turn("b", 6.0, 6.5)],
            10.0,
        );
        let kept: Vec<(&str, f64)> = short.iter().map(|t| (t.voice.as_str(), t.end - t.start)).collect();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[1].0, "b");
    }

    #[test]
    fn echoes_are_dropped() {
        let theirs = [(turn("a", 0.0, 5.0), "Shall we start with the launch date?".to_owned())];
        let mine = vec![
            (turn("me", 0.2, 4.0), "shall we start with the launch".to_owned()),
            (turn("me", 4.0, 5.0), "Yes, sure.".to_owned()),
            (turn("me", 9.0, 12.0), "Shall we start with the launch date?".to_owned()),
        ];
        let kept = without_echoes(mine, &theirs);
        let starts: Vec<f64> = kept.iter().map(|(t, _)| t.start).collect();
        assert_eq!(starts, [4.0, 9.0]);
    }

    /// Two loud seconds played by the Mac and picked up quieter by the
    /// microphone 30 ms later mostly disappear; the user's own voice doesn't.
    #[test]
    fn echo_is_removed() {
        let mut seed = 1u32;
        let mut noise = |n: usize| -> Vec<f32> {
            let mut next = || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as f32 / 65_536.0 - 0.5
            };
            // syllable-like bursts
            (0..n)
                .map(|i| if i / 2400 % 2 == 0 { next() * 0.4 } else { 0.0 })
                .collect()
        };
        let system = noise(10 * SAMPLE_RATE);
        let echo: Vec<f32> = (0..system.len())
            .map(|i| if i < 480 { 0.0 } else { system[i - 480] * 0.3 })
            .collect();
        let energy = |a: &[f32]| a[5 * SAMPLE_RATE..].iter().map(|x| x * x).sum::<f32>();
        assert!(energy(&remove_echo(&echo, &system)) < energy(&echo) * 0.05);
        let voice = noise(10 * SAMPLE_RATE);
        let quiet = vec![0.0; voice.len()];
        assert!(energy(&remove_echo(&voice, &quiet)) > energy(&voice) * 0.5);
    }

    #[test]
    fn labels() {
        let theirs = [
            (turn("s2", 0.0, 1.0), String::new()),
            (turn("s1", 1.0, 2.0), String::new()),
            (turn("s2", 2.0, 3.0), String::new()),
        ];
        let empty = Timeline::default();
        let labels = name_voices(&empty, &theirs, &[], None);
        assert_eq!(
            (labels["s2"].as_str(), labels["s1"].as_str()),
            ("Unknown 1", "Unknown 2")
        );
        assert!(is_unknown("Unknown 12") && !is_unknown("Unknown Artist"));
        // a one-to-one event names the other side, if we know who the user is
        let invited = ["Priya Shah".to_owned(), "Ana Ruiz".to_owned()];
        assert_eq!(
            name_voices(&empty, &theirs, &invited, Some("Priya Shah"))["s1"],
            "Ana Ruiz"
        );
        assert_eq!(name_voices(&empty, &theirs, &invited, None)["s1"], "Unknown 2");
        // calendars may only have first names; a voice split in two is still one person
        let invited = ["Ana".to_owned(), "Priya".to_owned()];
        let labels = name_voices(&empty, &theirs, &invited, Some("Priya Shah"));
        assert_eq!((labels["s1"].as_str(), labels["s2"].as_str()), ("Ana", "Ana"));
    }

    #[test]
    fn joining_lines() {
        let line = |speaker: &str, start: f64, text: &str| Line {
            start,
            end: start + 1.0,
            speaker: speaker.to_owned(),
            text: text.to_owned(),
        };
        let joined = join_lines(vec![
            line("Ana", 0.0, "One."),
            line("Ana", 2.0, "Two."),
            line("Tom", 4.0, "Three."),
            line("Ana", 6.0, "Four."),
            line("Ana", 30.0, "Five."),
        ]);
        let texts: Vec<&str> = joined.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["One. Two.", "Three.", "Four.", "Five."]);
    }
}
