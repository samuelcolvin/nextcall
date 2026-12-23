//! Starts the app: logging, configuration, the calendar loop on its own thread,
//! and the menu bar on the main thread.

mod activity;
mod audio;
mod calls;
mod config;
mod gemini;
mod git;
mod glossary;
mod ical;
mod logic;
mod menu;
mod models;
mod notes;
mod notifications;
mod phonon;
mod power;
mod say;
mod sessions;
mod short_title;
mod speakers;
mod store;
mod stt;
mod summary;
mod transcript;
mod tray;

use anyhow::{Context, Result as AnyhowResult};
use chrono::{DateTime, TimeDelta, Utc};
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread::{self, sleep};
use std::{env, io, panic, process};
use tracing::{error, info};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::{self, time::ChronoLocal};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Log timestamp format: RFC 3339 local time at whole-second precision —
/// chrono has no 1-digit fraction specifier, and microseconds are noise here.
const LOG_TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%:z";

/// Sets up tracing to a per-process temp file and stderr, returning the log
/// path so the tray menu's "View Log" item can open it. A fresh file per run
/// (pid in the name) means old logs never get clobbered mid-read.
fn init_logging() -> AnyhowResult<String> {
    let log_path = env::temp_dir()
        .join(format!("nextcall-{}.log", process::id()))
        .to_string_lossy()
        .into_owned();

    // Create the file up front so "View Log" works before the first entry
    let _log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;

    // Set up tracing subscriber with both file and stderr output
    let writer_path = log_path.clone();
    let file_layer = fmt::layer()
        .with_writer(move || {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&writer_path)
                .expect("Failed to open log file")
        })
        .with_timer(ChronoLocal::new(LOG_TIME_FORMAT.to_owned()))
        .with_ansi(false)
        .with_target(false);

    let stderr_layer = fmt::layer()
        .with_writer(io::stderr)
        .with_timer(ChronoLocal::new(LOG_TIME_FORMAT.to_owned()))
        .with_ansi(true)
        .with_target(false);

    tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr_layer)
        .with(LevelFilter::INFO)
        .init();

    Ok(log_path)
}

/// Logs a fatal error, surfaces it as a notification, and exits.
fn fatal(subtitle: &str, message: &str) -> ! {
    error!("Fatal error: {message}");
    notifications::send("Nextcall Configuration", Some(subtitle), message, None);
    process::exit(1);
}

/// `nextcall process <folder>`: transcribes a recorded call again and prints the
/// Markdown, saving nothing. For trying out a fix on calls whose audio is still
/// there. Uses Gemini if it's configured.
#[expect(clippy::print_stdout, reason = "the output of the command")]
fn process_command(folder: &str) -> AnyhowResult<()> {
    let config = config::get_config()?.context("nextcall.toml not found")?;
    println!("{}", sessions::preview(Path::new(folder), &config)?);
    Ok(())
}

/// Starts the threads that record calls and write their transcripts, if a
/// transcripts repo is configured.
fn start_transcripts(config: &config::Config) {
    if config.transcripts.is_none() {
        return;
    }
    let (finished, wake) = mpsc::channel();
    let worker_config = config.clone();
    thread::spawn(move || sessions::work(&worker_config, &wake));
    let config = config.clone();
    thread::spawn(move || {
        sessions::recover();
        // pick up what was recovered
        let _ = finished.send(());
        if menu::should_ask_permissions() {
            audio::request_permissions();
            speakers::ask_for_accessibility();
        }
        calls::run(&config, &finished);
    });
}

fn main() {
    #[expect(clippy::print_stderr, reason = "there is no log to write to")]
    match init_logging() {
        Ok(log_path) => tray::set_log_path(&log_path),
        Err(e) => eprintln!("Failed to initialize logging: {e}"),
    }

    let args: Vec<String> = env::args().skip(1).collect();
    if let [command, folder] = args.as_slice()
        && command == "process"
    {
        if let Err(err) = process_command(folder) {
            error!("{err:#}");
            process::exit(1);
        }
        return;
    }

    info!("Nextcall starting up");

    notifications::startup();
    power::start();

    let config = match config::get_config() {
        Ok(Some(config)) => config,
        Ok(None) => {
            fatal(
                "WARNING: nextcall.toml not found",
                "Create ~/nextcall.toml to configure Nextcall",
            );
        }
        Err(err) => fatal("ERROR", &format!("{err:#}")),
    };

    info!("Configuration loaded: {config}");

    // download the Phonon model in the background so the first alert can use
    // it (until then speech falls back to `say`)
    if let Some(voice) = config.speech_voice() {
        phonon::prefetch(voice);
    }
    // the menu's "Check audio" item needs the voice too; the callback is a
    // plain C fn so it reads it from a static rather than a closure
    let _ = VOICE.set(config.speech_voice().map(str::to_owned));
    tray::set_check_audio(check_audio);
    menu::init(&config);
    start_transcripts(&config);

    // Calendar polling and alerting run off the main thread so the AppKit run
    // loop below is never blocked by network requests.
    thread::spawn(move || {
        if let Err(err) = background(&config) {
            fatal("ERROR", &err.to_string());
        }
    });

    // Blocks forever running the menu bar app; "Quit" terminates the process.
    tray::run()
}

/// The configured Phonon voice (`None`: macOS `say`), stashed for
/// [`check_audio`], which has no closure context because it's handed to the
/// tray as a C function pointer.
static VOICE: OnceLock<Option<String>> = OnceLock::new();

/// Set while an audio check is speaking, so repeat clicks on "Check audio"
/// don't stack overlapping announcements.
static AUDIO_CHECK_RUNNING: AtomicBool = AtomicBool::new(false);

/// The menu's "Check audio" action: speaks a test phrase via the same path
/// alerts use (Phonon or `say`), logging the outcome and raising a
/// notification on failure. Runs on a tray background queue, so blocking is
/// fine; catches panics since unwinding across the C boundary would abort.
extern "C" fn check_audio() {
    if AUDIO_CHECK_RUNNING.swap(true, Ordering::SeqCst) {
        info!("audio check already running, ignoring");
        return;
    }
    let voice = VOICE.get().and_then(Option::as_deref);
    info!("audio check: speaking test phrase, in call: {}", activity::in_call());
    let phrase = audio_check_phrase(voice);
    let result = panic::catch_unwind(|| say::say(&phrase, voice));
    match result {
        Ok(Ok(())) => info!("audio check: finished"),
        Ok(Err(err)) => {
            error!("audio check failed: {err:#}");
            notifications::send("Nextcall", Some("Audio check failed"), &format!("{err:#}"), None);
        }
        Err(_) => error!("audio check panicked"),
    }
    AUDIO_CHECK_RUNNING.store(false, Ordering::SeqCst);
}

/// The audio check's test phrase, naming the engine that will speak it, so the
/// user can tell Phonon from the `say` fallback (e.g. while still downloading).
/// "Next-call" is hyphenated so both engines say it as two words.
fn audio_check_phrase(voice: Option<&str>) -> String {
    match voice {
        Some(voice) => match phonon::ready_voice(voice) {
            Some(name) => format!("This is Next-call, using the Phonon model with the {name} voice."),
            None => format!("This is Next-call, using the macOS say command, as the Phonon {voice} voice isn't ready."),
        },
        None => "This is Next-call, using the macOS say command.".to_owned(),
    }
}

/// How long before each scheduled tick the calendar is fetched, so network
/// latency never delays an alert firing at its exact instant.
const FETCH_LEAD: TimeDelta = TimeDelta::seconds(20);

/// The main loop: almost stateless. Each tick asks the feed for the calendar
/// (cached, network at most once per TTL), reads call activity and the tray's
/// dismiss toggle, lets the pure [`logic::step`] decide display/alert/sleep,
/// applies the side effects, and sleeps. The only state: the feed's cache,
/// the previous tick's timestamp (alerts exactly-once) and a log-only var.
fn background(config: &config::Config) -> AnyhowResult<()> {
    let mut feed = ical::CalendarFeed::new(config.ical_url.clone());
    let mut prev_tick = Utc::now();
    let mut scheduled = Utc::now();
    // Previous tick's dismissal, kept only to log transitions.
    let mut prev_dismissed: Option<DateTime<Utc>> = None;

    loop {
        // warm the cache ~FETCH_LEAD before the scheduled tick so network
        // latency never delays it (usually a no-op cache hit)
        // failures surface as the tray's warning icon (self-clearing on the
        // next successful fetch) plus a log entry — not a notification
        let fetch_error = feed.fetch(Utc::now());
        menu::set_problem(menu::Problem::Calendar, fetch_error);
        menu::set_events(feed.events());
        sleep_until(scheduled);

        let now = Utc::now();
        // cache hit: re-selects the calendar window at the tick itself, so
        // next_call isn't up to a sleep-length stale
        let cal = feed.cal(now);
        // the tray owns the dismiss toggle; read it like call activity and
        // match against the call that is still next - a stale value (the call
        // changed while we slept) must never mute a different call
        let dismissed = tray::dismissed_ts().and_then(|ts| {
            let event = cal.next_call.as_ref()?;
            (event.start_time.timestamp() == ts).then_some(event.start_time)
        });
        if dismissed != prev_dismissed {
            info!("dismissed call: {dismissed:?}");
            prev_dismissed = dismissed;
        }
        let in_call = activity::in_call();
        let step = logic::step(&cal, now, prev_tick, in_call, dismissed);
        menu::set_next_call(&step.title, cal.next_call.as_ref().map(|e| e.summary.as_str()));
        // arm the menu's "Alert next call" switch with the call it would act on
        // (0 disables it: no upcoming call) and expire a stale dismissal
        tray::set_dismiss_target(cal.next_call.as_ref().map_or(0, |e| e.start_time.timestamp()));
        menu::check_permissions();
        if let Some((event, minutes)) = step.alert {
            logic::fire_alert(&event, minutes, in_call, config.speech_voice());
        }

        prev_tick = now;
        scheduled = now + TimeDelta::from_std(step.sleep)?;
        info!(
            "sleeping {:.2}s until {}",
            step.sleep.as_secs_f64(),
            scheduled.format("%H:%M:%S")
        );
        // long leg of the sleep; zero when the next tick is <= FETCH_LEAD away
        sleep_until(scheduled - FETCH_LEAD);
    }
}

/// Sleeps until the wall-clock instant `t` (no-op if already past). Wall time
/// rather than `Instant`: `Instant` doesn't advance during system sleep, and
/// alert firing can block for seconds; recomputing keeps ticks on schedule.
fn sleep_until(t: DateTime<Utc>) {
    if let Ok(duration) = t.signed_duration_since(Utc::now()).to_std() {
        sleep(duration.min(logic::DEFAULT_CHECK_INTERVAL));
    }
}
