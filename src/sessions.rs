//! Recorded calls on disk, and the worker that turns them into notes.
//!
//! Each call has a folder in `~/Library/Application Support/nextcall/recordings/`
//! holding its audio, the call window's log and `call.json`. Every step is saved
//! there, so a crash, a restart or being offline only delays a transcript.

use anyhow::{Context, Result as AnyhowResult};
use chrono::{DateTime, Local, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::gemini::Gemini;
use crate::menu::{self, Problem};
use crate::summary::{self, Summary};
use crate::transcript::{self, Transcript};
use crate::{audio, git, models, notes, notifications, store};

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
        if matches!(
            wake.recv_timeout(RETRY_EVERY),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ) {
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
            let keep = TimeDelta::days(i64::from(transcripts.keep_audio_days));
            if Utc::now() - end > keep {
                info!(
                    "deleting the audio of a call older than {} days",
                    transcripts.keep_audio_days
                );
                session.delete()?;
            }
        }
    }
    if any_note {
        git::push(&repo).context("pushing transcripts, will try again")?;
    }
    result
}

/// Takes one call as far as it can go: transcribe, summarise, write, commit.
fn process(session: &mut Session, config: &Config, repo: &Path) -> AnyhowResult<()> {
    let gemini = config.gemini.as_ref().and_then(Gemini::from_config);
    let meta = &session.meta;
    if meta.note.is_some() && (meta.summarised || gemini.is_none()) || meta.attempts >= MAX_ATTEMPTS {
        return Ok(());
    }
    if git::is_busy(repo) {
        anyhow::bail!("a merge or rebase is in progress in {}", repo.display());
    }

    let transcript = match store::read_json(&session.dir.join(TRANSCRIPT_FILE)) {
        Some(transcript) => transcript,
        None => match transcribe(session, config) {
            Ok(transcript) => transcript,
            Err(err) => {
                session.meta.attempts += 1;
                session.save()?;
                if session.meta.attempts == MAX_ATTEMPTS {
                    let message = "The recording is kept, see the log";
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
        session.meta.summarised = transcript.lines.is_empty() || gemini.is_none();
        session.save()?;
    }
    let Some(note) = session.meta.note.clone() else {
        return Ok(());
    };

    let mut summary = Ok(());
    if let Some(gemini) = gemini.filter(|_| !session.meta.summarised) {
        match summarise(&session.meta, &title, &transcript, &gemini, config) {
            Ok(summary) => {
                let file = repo.join(&note);
                // leave the file alone if the user has edited, moved or deleted it
                if fs::read_to_string(&file).is_ok_and(|text| text == plain) {
                    fs::write(
                        &file,
                        notes::render(&session.meta, &transcript, Some((&summary, gemini.model()))),
                    )?;
                }
                session.meta.summarised = true;
                session.save()?;
            }
            Err(err) => {
                if Utc::now() - session.meta.start > SUMMARY_DEADLINE {
                    session.meta.summarised = true;
                    session.save()?;
                }
                summary = Err(err.context("summarising, will try again"));
            }
        }
    }
    if repo.join(&note).exists() {
        git::commit(repo, &note, &format!("Call notes: {title}"))?;
    }
    summary
}

/// Transcribes a call and saves the result in its folder.
fn transcribe(session: &Session, config: &Config) -> AnyhowResult<Transcript> {
    let meta = &session.meta;
    menu::set_processing(Some(meta.title.as_ref().unwrap_or(&meta.app_name).clone()));
    let transcript = transcript::transcribe(&session.dir, &meta.program, &meta.attendees, config)?;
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
) -> AnyhowResult<Summary> {
    let me = config.my_label();
    let mut people = vec![me.to_owned()];
    // the calendar's spelling of the user's name mustn't look like someone else
    let invited = crate::speakers::without_me(&meta.attendees, me).unwrap_or_else(|| meta.attendees.iter().collect());
    for name in transcript.participants.iter().chain(invited) {
        if !people.iter().any(|known| crate::speakers::same_name(known, name)) {
            people.push(name.clone());
        }
    }
    summary::summarise(gemini, title, &people, me, transcript)
}

/// `path`, or the same with "-2" and so on if the repo already has that file.
fn free_path(repo: &Path, path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let numbered = (2..).map(|n| path.with_file_name(format!("{stem}-{n}.md")));
    let mut candidates = std::iter::once(path.to_owned()).chain(numbered);
    candidates
        .find(|path| !repo.join(path).exists())
        .unwrap_or_else(|| path.to_owned())
}

/// Processes one recorded call from scratch and returns its Markdown, without
/// saving, committing or pushing anything. For `nextcall process <folder>`.
pub fn preview(dir: &Path, config: &Config) -> AnyhowResult<String> {
    let session = Session::open(dir).with_context(|| format!("no recorded call in {}", dir.display()))?;
    let meta = &session.meta;
    let transcript = transcript::transcribe(dir, &meta.program, &meta.attendees, config)?;
    let title = notes::title(meta, &transcript);
    let gemini = config.gemini.as_ref().and_then(Gemini::from_config);
    let summary = gemini
        .as_ref()
        .and_then(|gemini| {
            summarise(meta, &title, &transcript, gemini, config)
                .inspect_err(|err| error!("no summary: {err:#}"))
                .ok()
        })
        .zip(gemini.as_ref());
    let summary = summary.as_ref().map(|(summary, gemini)| (summary, gemini.model()));
    Ok(notes::render(meta, &transcript, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_paths() {
        let repo = std::env::temp_dir().join(format!("nextcall-paths-{}", std::process::id()));
        fs::create_dir_all(&repo).unwrap();
        let path = Path::new("call.md");
        assert_eq!(free_path(&repo, path), path);
        fs::write(repo.join("call.md"), "").unwrap();
        fs::write(repo.join("call-2.md"), "").unwrap();
        assert_eq!(free_path(&repo, path), Path::new("call-3.md"));
        fs::remove_dir_all(&repo).unwrap();
    }
}
