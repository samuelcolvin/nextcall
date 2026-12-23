//! Recorded calls on disk, and the worker that turns them into notes.
//!
//! Each call has a folder in `~/Library/Application Support/nextcall/recordings/`
//! holding its audio, the call window's log and `call.json`. Every step is saved
//! there, so a crash, a restart or being offline only delays a transcript.

use anyhow::{Context, Result as AnyhowResult};
use chrono::{DateTime, Local, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::iter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::gemini::{Gemini, Rejected};
use crate::glossary::{self, Glossary};
use crate::menu::{self, Problem};
use crate::summary::{self, Summary};
use crate::transcript::{self, Transcript};
use crate::{audio, git, models, notes, notifications, speakers, store};

/// Name of the call window's log within a call's folder.
pub const WINDOWS_FILE: &str = "windows.jsonl";
const META_FILE: &str = "call.json";
const TRANSCRIPT_FILE: &str = "transcript.json";

/// How often unfinished work, such as a push while offline, is tried again.
const RETRY_EVERY: Duration = Duration::from_secs(600);
/// Failed attempts to transcribe a call before giving up on it.
const MAX_ATTEMPTS: u32 = 5;
/// How long a missing summary is still tried for.
const SUMMARY_DEADLINE: TimeDelta = TimeDelta::days(3);
/// Wait after the first failed summary. It doubles with each failure, up to
/// [`LONGEST_WAIT`], because some failed requests are charged for.
const FIRST_WAIT: TimeDelta = TimeDelta::minutes(10);
const LONGEST_WAIT: TimeDelta = TimeDelta::hours(12);
/// Least days the audio of a call that couldn't be transcribed is kept.
const KEEP_FAILED_DAYS: u32 = 30;

/// What is known about a recorded call, and how far its processing has got.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub start: DateTime<Utc>,
    /// `None` while recording, or after a crash.
    pub end: Option<DateTime<Utc>>,
    /// Bundle ID of the app the call was in.
    pub program: String,
    /// The app's name for people: "Google Meet".
    pub app_name: String,
    /// From the matching calendar event; `None` for an unscheduled call.
    pub title: Option<String>,
    pub attendees: Vec<String>,
    /// The file in the transcripts repo, once written.
    #[serde(default)]
    pub note: Option<PathBuf>,
    /// The note has a summary, or will never get one.
    #[serde(default)]
    pub summarised: bool,
    /// Failed attempts to transcribe.
    #[serde(default)]
    pub attempts: u32,
    /// SHA-256 of the note as first written, to tell whether the user has
    /// edited it since. `None` for calls saved before this was recorded.
    #[serde(default)]
    pub note_hash: Option<String>,
    /// Failed attempts to summarise, and when the last one was.
    #[serde(default)]
    pub summary_attempts: u32,
    #[serde(default)]
    pub summary_tried: Option<DateTime<Utc>>,
}

impl Meta {
    /// A call that is starting. `program` is a bundle ID.
    pub fn new(start: DateTime<Utc>, program: &str, app_name: &str) -> Self {
        Self {
            start,
            end: None,
            program: program.to_owned(),
            app_name: app_name.to_owned(),
            title: None,
            attendees: Vec::new(),
            note: None,
            summarised: false,
            attempts: 0,
            note_hash: None,
            summary_attempts: 0,
            summary_tried: None,
        }
    }
}

/// A recorded call: its folder and the contents of `call.json`.
pub struct Session {
    pub dir: PathBuf,
    pub meta: Meta,
}

impl Session {
    /// Creates the folder for a call that is starting.
    pub fn create(meta: Meta) -> AnyhowResult<Self> {
        let name = meta.start.with_timezone(&Local).format("%Y-%m-%d-%H%M%S").to_string();
        let dir = store::dir()?.join("recordings").join(name);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let session = Self { dir, meta };
        session.save()?;
        Ok(session)
    }

    /// Opens an existing folder; `None` if it isn't a call's.
    pub fn open(dir: &Path) -> Option<Self> {
        let meta = store::read_json(&dir.join(META_FILE))?;
        Some(Self {
            dir: dir.to_owned(),
            meta,
        })
    }

    pub fn save(&self) -> AnyhowResult<()> {
        store::write_json(&self.dir.join(META_FILE), &self.meta)
    }

    /// Deletes the call's folder, audio included, for good.
    pub fn delete(self) -> AnyhowResult<()> {
        fs::remove_dir_all(&self.dir).with_context(|| format!("deleting {}", self.dir.display()))
    }

    /// All calls, oldest first.
    fn all() -> AnyhowResult<Vec<Self>> {
        let dir = store::dir()?.join("recordings");
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(Vec::new());
        };
        let mut sessions: Vec<Self> = entries.flatten().filter_map(|e| Self::open(&e.path())).collect();
        sessions.sort_by_key(|s| s.meta.start);
        Ok(sessions)
    }
}

/// Completes calls that were being recorded when the app last quit or crashed.
/// Must run before any new recording starts, which would look the same.
pub fn recover() {
    for mut session in Session::all().unwrap_or_default() {
        if session.meta.end.is_none() {
            let seconds = audio::recorded_seconds(&session.dir);
            info!("found an unfinished recording of {seconds:.0} s");
            #[expect(clippy::cast_possible_truncation, reason = "whole seconds of a call")]
            let length = TimeDelta::seconds(seconds as i64);
            session.meta.end = Some(session.meta.start + length);
            if let Err(err) = session.save() {
                error!("recovering a recording failed: {err:#}");
            }
        }
    }
}

/// The worker thread: processes finished calls one at a time, oldest first,
/// then waits for `wake` or [`RETRY_EVERY`]. Never returns while `wake` is open.
pub fn work(config: &Config, wake: &Receiver<()>) {
    // fetch the models now rather than after the first call
    for model in [models::SPEAKRS, models::COHERE] {
        if let Err(err) = model.ensure() {
            warn!("downloading a call model failed, trying again after a call: {err:#}");
        }
    }
    loop {
        let result = process_all(config);
        if let Err(err) = &result {
            error!("processing calls failed: {err:#}");
        }
        menu::set_problem(Problem::Transcripts, result.is_err());
        if matches!(wake.recv_timeout(RETRY_EVERY), Err(RecvTimeoutError::Disconnected)) {
            return;
        }
        // one pass covers everything that has arrived
        while wake.try_recv().is_ok() {}
    }
}

/// One pass over all calls, then a push. A failing call doesn't hold up the
/// others; the last error is returned.
fn process_all(config: &Config) -> AnyhowResult<()> {
    let Some(transcripts) = &config.transcripts else {
        return Ok(());
    };
    let repo = transcripts.repo()?;
    let mut result = Ok(());
    let mut any_note = false;
    for mut session in Session::all()? {
        let Some(end) = session.meta.end else { continue };
        let is_new = session.meta.note.is_none();
        if let Err(err) = process(&mut session, config, &repo) {
            result = Err(err.context(format!("call of {}", session.meta.start)));
        }
        if is_new && session.meta.note.is_some() {
            menu::set_saved();
        }
        menu::set_processing(None);
        if let Some(note) = &session.meta.note {
            any_note = true;
            menu::set_last_transcript(repo.join(note));
        }
        if expired(&session.meta, end, Utc::now(), transcripts.keep_audio_days) {
            info!("deleting the audio of an old call");
            // the other calls and the push still go ahead
            if let Err(err) = session.delete() {
                result = Err(err);
            }
        }
    }
    if any_note {
        git::push(&repo).context("pushing transcripts, will try again")?;
    }
    result
}

/// Takes one call as far as it can go: transcribe, summarise, write, commit.
/// A summary can also change the glossary, which is then committed too.
fn process(session: &mut Session, config: &Config, repo: &Path) -> AnyhowResult<()> {
    let gemini = config.gemini.as_ref().and_then(Gemini::from_config);
    let meta = &session.meta;
    if meta.note.is_some() && (meta.summarised || gemini.is_none()) || meta.attempts >= MAX_ATTEMPTS {
        return Ok(());
    }
    if git::is_busy(repo) {
        anyhow::bail!("a merge or rebase is in progress in {}", repo.display());
    }

    let mut glossary = Glossary::read(repo);
    let transcript = match store::read_json(&session.dir.join(TRANSCRIPT_FILE)) {
        Some(transcript) => transcript,
        None => match transcribe(session, config, &glossary) {
            Ok(transcript) => transcript,
            Err(err) => {
                session.meta.attempts += 1;
                session.save()?;
                if session.meta.attempts == MAX_ATTEMPTS {
                    let message = "The recording is kept for at least 30 days, see the log";
                    notifications::send("Nextcall", Some("A call couldn't be transcribed"), message, None);
                }
                return Err(err);
            }
        },
    };
    let title = notes::title(&session.meta, &transcript);
    let plain = notes::render(&session.meta, &transcript, None);

    // save without a summary first, in case Gemini fails or takes long
    if session.meta.note.is_none() {
        let path = free_path(repo, &notes::path(&session.meta, &title));
        let file = repo.join(&path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&file, &plain).with_context(|| format!("writing {}", file.display()))?;
        session.meta.note = Some(path);
        session.meta.note_hash = Some(digest(&plain));
        session.meta.summarised = transcript.lines.is_empty() || gemini.is_none();
        session.save()?;
    }
    let Some(note) = session.meta.note.clone() else {
        return Ok(());
    };

    let mut summary = Ok(());
    let mut learned = None;
    let due = !session.meta.summarised && summary_due(&session.meta, Utc::now());
    if let Some(gemini) = gemini.filter(|_| due) {
        match summarise(&session.meta, &title, &transcript, &gemini, config, &glossary) {
            Ok(summary) => {
                let file = repo.join(&note);
                // leave the file alone if the user has edited, moved or deleted it
                let hash = session.meta.note_hash.as_deref();
                if fs::read_to_string(&file).is_ok_and(|text| untouched(&text, hash, &plain)) {
                    fs::write(
                        &file,
                        notes::render(&session.meta, &transcript, Some((&summary, gemini.model()))),
                    )?;
                }
                session.meta.summarised = true;
                session.save()?;
                learned = Some(summary.glossary);
            }
            Err(err) => {
                let now = Utc::now();
                session.meta.summary_attempts += 1;
                session.meta.summary_tried = Some(now);
                let rejected = err.downcast_ref::<Rejected>().is_some();
                session.meta.summarised = rejected || now - session.meta.start > SUMMARY_DEADLINE;
                session.save()?;
                let outcome = if session.meta.summarised {
                    "summarising, giving up"
                } else {
                    "summarising, will try again"
                };
                summary = Err(err.context(outcome));
            }
        }
    }
    if repo.join(&note).exists() {
        git::commit(repo, &note, &format!("Call notes: {title}"))?;
    }
    if let Some(edit) = learned
        && glossary.apply(&edit)
    {
        glossary.write(repo)?;
        git::commit(repo, Path::new(glossary::FILE), "Update the glossary")?;
    }
    summary
}

/// Whether to ask for a summary now. After a failure the wait is
/// [`FIRST_WAIT`], doubling with each further one up to [`LONGEST_WAIT`].
fn summary_due(meta: &Meta, now: DateTime<Utc>) -> bool {
    meta.summary_tried.is_none_or(|tried| {
        let doublings = meta.summary_attempts.saturating_sub(1).min(16);
        now - tried >= (FIRST_WAIT * 2i32.pow(doublings)).min(LONGEST_WAIT)
    })
}

/// Whether a note is still as we wrote it, going by the hash saved then. A call
/// saved without one is compared with `plain`, the note rendered again, which
/// can differ after a change of timezone or version.
fn untouched(text: &str, hash: Option<&str>, plain: &str) -> bool {
    match hash {
        Some(hash) => digest(text) == hash,
        None => text == plain,
    }
}

/// SHA-256 of `text` in hex.
fn digest(text: &str) -> String {
    models::hex(&Sha256::digest(text.as_bytes()))
}

/// Whether to delete a call's folder, audio included: `keep_days` after a call
/// with a note ended, or at least [`KEEP_FAILED_DAYS`] after one we gave up
/// transcribing. A call still to be transcribed is never deleted.
fn expired(meta: &Meta, end: DateTime<Utc>, now: DateTime<Utc>, keep_days: u32) -> bool {
    let days = match (&meta.note, meta.attempts >= MAX_ATTEMPTS) {
        (Some(_), _) => Some(keep_days),
        (None, true) => Some(keep_days.max(KEEP_FAILED_DAYS)),
        (None, false) => None,
    };
    days.is_some_and(|days| now - end > TimeDelta::days(i64::from(days)))
}

/// Transcribes a call and saves the result in its folder.
fn transcribe(session: &Session, config: &Config, glossary: &Glossary) -> AnyhowResult<Transcript> {
    let meta = &session.meta;
    menu::set_processing(Some(meta.title.as_ref().unwrap_or(&meta.app_name).clone()));
    let transcript = transcript::transcribe(&session.dir, &meta.program, &meta.attendees, config, glossary)?;
    store::write_json(&session.dir.join(TRANSCRIPT_FILE), &transcript)?;
    Ok(transcript)
}

/// Asks Gemini about a call, naming everyone who may have been on it.
fn summarise(
    meta: &Meta,
    title: &str,
    transcript: &Transcript,
    gemini: &Gemini,
    config: &Config,
    glossary: &Glossary,
) -> AnyhowResult<Summary> {
    let me = config.my_label();
    let mut people = vec![me.to_owned()];
    // the calendar's spelling of the user's name mustn't look like someone else
    let invited = speakers::without_me(&meta.attendees, me).unwrap_or_else(|| meta.attendees.iter().collect());
    for name in transcript.participants.iter().chain(invited) {
        if !people.iter().any(|known| speakers::same_name(known, name)) {
            people.push(name.clone());
        }
    }
    summary::summarise(gemini, title, &people, me, transcript, glossary.terms())
}

/// `path`, or the same with "-2" and so on if the repo already has that file.
fn free_path(repo: &Path, path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let numbered = (2..).map(|n| path.with_file_name(format!("{stem}-{n}.md")));
    let mut candidates = iter::once(path.to_owned()).chain(numbered);
    candidates
        .find(|path| !repo.join(path).exists())
        .unwrap_or_else(|| path.to_owned())
}

/// Processes one recorded call from scratch and returns its Markdown, without
/// saving, committing or pushing anything. The changes Gemini would make to the
/// glossary follow the note. For `nextcall process <folder>`.
pub fn preview(dir: &Path, config: &Config) -> AnyhowResult<String> {
    let session = Session::open(dir).with_context(|| format!("no recorded call in {}", dir.display()))?;
    let meta = &session.meta;
    let repo = config
        .transcripts
        .as_ref()
        .and_then(|transcripts| transcripts.repo().ok());
    let glossary = repo.map_or_default(|repo| Glossary::read(&repo));
    let transcript = transcript::transcribe(dir, &meta.program, &meta.attendees, config, &glossary)?;
    let title = notes::title(meta, &transcript);
    let gemini = config.gemini.as_ref().and_then(Gemini::from_config);
    let summary = gemini
        .as_ref()
        .and_then(|gemini| {
            summarise(meta, &title, &transcript, gemini, config, &glossary)
                .inspect_err(|err| error!("no summary: {err:#}"))
                .ok()
        })
        .zip(gemini.as_ref());
    let summary = summary.as_ref().map(|(summary, gemini)| (summary, gemini.model()));
    let mut out = notes::render(meta, &transcript, summary);
    if let Some((summary, _)) = summary {
        let edit = &summary.glossary;
        let _ = write!(out, "\nGlossary: add {:?}, remove {:?}\n", edit.add, edit.remove);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process};

    /// Failed summaries are asked for again after 10, 20, 40 minutes and so on.
    #[test]
    fn summary_waits_double() {
        let now = Utc::now();
        let mut meta = Meta::new(now, "us.zoom.xos", "Zoom");
        assert!(summary_due(&meta, now));
        let due_after = |meta: &Meta, minutes| summary_due(meta, now + TimeDelta::minutes(minutes));
        meta.summary_tried = Some(now);
        meta.summary_attempts = 1;
        assert!(!due_after(&meta, 9) && due_after(&meta, 10));
        meta.summary_attempts = 3;
        assert!(!due_after(&meta, 39) && due_after(&meta, 40));
        meta.summary_attempts = 40;
        assert!(!due_after(&meta, 12 * 60 - 1) && due_after(&meta, 12 * 60));
    }

    /// The saved hash decides, so a note rendered differently today, as after
    /// changing timezone, still counts as ours.
    #[test]
    fn edited_notes() {
        let hash = digest("as written");
        assert!(untouched("as written", Some(&hash), "rendered differently"));
        assert!(!untouched("edited", Some(&hash), "edited"));
        assert!(untouched("old call", None, "old call"));
        assert!(!untouched("edited", None, "old call"));
    }

    #[test]
    fn old_audio_is_deleted() {
        let now = Utc::now();
        let days = TimeDelta::days;
        let mut meta = Meta::new(now, "us.zoom.xos", "Zoom");
        // still to be transcribed, however old
        assert!(!expired(&meta, now - days(400), now, 7));
        meta.attempts = MAX_ATTEMPTS;
        assert!(!expired(&meta, now - days(29), now, 7));
        assert!(expired(&meta, now - days(31), now, 7));
        assert!(!expired(&meta, now - days(31), now, 60));
        meta.note = Some(PathBuf::from("call.md"));
        assert!(!expired(&meta, now - days(6), now, 7));
        assert!(expired(&meta, now - days(8), now, 7));
    }

    #[test]
    fn free_paths() {
        let repo = env::temp_dir().join(format!("nextcall-paths-{}", process::id()));
        fs::create_dir_all(&repo).unwrap();
        let path = Path::new("call.md");
        assert_eq!(free_path(&repo, path), path);
        fs::write(repo.join("call.md"), "").unwrap();
        fs::write(repo.join("call-2.md"), "").unwrap();
        assert_eq!(free_path(&repo, path), Path::new("call-3.md"));
        fs::remove_dir_all(&repo).unwrap();
    }
}
