//! Everything the menu bar item and its menu show, kept in one place so the
//! calendar loop, the call recorder and menu clicks can each update their part.
//!
//! The tray asks for the menu's content ([`model`]) every time it opens, because
//! the calendar loop can sleep for minutes and would leave a finished call listed.

use chrono::{DateTime, Local, TimeDelta, Utc};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_char};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tracing::{error, info};

use crate::config::Config;
use crate::gemini::Gemini;
use crate::ical::NextEvent;
use crate::short_title::ShortTitles;
use crate::store::Settings;
use crate::{logic, speakers, tray};

/// Longest call title in the menu; more would make the menu very wide.
const MAX_TITLE_CHARS: usize = 60;

/// How long the menu says "Meeting saved".
const SHOW_SAVED_FOR: TimeDelta = TimeDelta::minutes(5);

/// Something that shows the warning icon until it's resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// The calendar can't be fetched.
    Calendar,
    /// A transcript can't be written, summarised or pushed.
    Transcripts,
}

/// The call being recorded.
pub struct OngoingCall {
    /// The calendar's title, or for an ad-hoc call the app's name.
    pub title: String,
    /// The call isn't in the calendar.
    pub adhoc: bool,
}

/// The state behind the menu.
struct Menu {
    /// Known calls; `None` until the calendar has loaded once.
    events: Option<Vec<NextEvent>>,
    /// Countdown from [`logic::step`] and the full title of the call it is for.
    countdown: String,
    next_title: Option<String>,
    recording: Option<OngoingCall>,
    /// Title of the finished call being processed.
    processing: Option<String>,
    /// When the notes of the latest call were saved in this run of the app.
    saved: Option<DateTime<Utc>>,
    problems: BTreeSet<Problem>,
    /// Set by "Don't transcribe this call" until the recorder has acted on it.
    skip_requested: bool,
    last_transcript: Option<PathBuf>,
    settings: Settings,
    /// `transcripts.enabled` from the config; `None` when the feature is off.
    transcribe_default: Option<bool>,
    titles: ShortTitles,
}

static MENU: Mutex<Option<Menu>> = Mutex::new(None);

/// Runs `f` on the menu state. Keep `f` short: opening the menu waits for this lock.
fn with<T>(f: impl FnOnce(&mut Menu) -> T) -> Option<T> {
    let mut guard: MutexGuard<'_, Option<Menu>> = MENU.lock().unwrap_or_else(PoisonError::into_inner);
    guard.as_mut().map(f)
}

/// Sets up the state from the config and connects the tray's menu to it. Until
/// this is called every other function here does nothing.
pub fn init(config: &Config) {
    let menu = Menu {
        events: None,
        countdown: "...".to_owned(),
        next_title: None,
        recording: None,
        processing: None,
        saved: None,
        problems: BTreeSet::new(),
        skip_requested: false,
        last_transcript: None,
        settings: Settings::load(),
        transcribe_default: config.transcripts.as_ref().map(|t| t.enabled),
        titles: ShortTitles::load(config.gemini.as_ref().and_then(Gemini::for_titles)),
    };
    *MENU.lock().unwrap_or_else(PoisonError::into_inner) = Some(menu);
    tray::set_menu(menu_model, free_model, menu_action);
}

/// Replaces the known calls, and asks for short titles of today's.
pub fn set_events(events: &[NextEvent]) {
    let titles = with(|menu| {
        menu.events = Some(events.to_vec());
        menu.titles.clone()
    });
    if let Some(titles) = titles {
        let list = logic::call_list(events, Utc::now(), &Local);
        titles.prepare(list.now.iter().chain(&list.today).map(|e| e.summary.as_str()), render);
    }
}

/// Sets the countdown and the call it belongs to, and redraws the menu bar text.
pub fn set_next_call(countdown: &str, title: Option<&str>) {
    with(|menu| {
        countdown.clone_into(&mut menu.countdown);
        menu.next_title = title.map(str::to_owned);
    });
    render();
}

/// The known calls; see [`set_events`].
pub fn events() -> Vec<NextEvent> {
    with(|menu| menu.events.clone()).flatten().unwrap_or_default()
}

/// Sets the call being recorded, which shows the microphone icon.
pub fn set_recording(call: Option<OngoingCall>) {
    tray::set_recording(call.is_some());
    with(|menu| {
        menu.recording = call;
        // a click that came too late mustn't skip the next call
        menu.skip_requested = false;
    });
    render();
}

/// Sets the title of the finished call being processed, for the status line.
pub fn set_processing(title: Option<String>) {
    with(|menu| menu.processing = title);
}

/// Reports that a call's notes were just saved, for the status line.
pub fn set_saved() {
    with(|menu| menu.saved = Some(Utc::now()));
}

/// Reports a problem, or that it's gone. The warning icon shows while any is left.
pub fn set_problem(problem: Problem, present: bool) {
    let any = with(|menu| {
        if present {
            menu.problems.insert(problem);
        } else {
            menu.problems.remove(&problem);
        }
        !menu.problems.is_empty()
    });
    tray::set_warning(any.unwrap_or(present));
}

/// Sets the file "Open last transcript" opens.
pub fn set_last_transcript(path: PathBuf) {
    with(|menu| menu.last_transcript = Some(path));
}

/// Whether calls should be transcribed: the menu switch, or the config's
/// default if it has never been used. False when transcripts aren't set up.
pub fn transcribing() -> bool {
    with(|menu| {
        menu.transcribe_default
            .is_some_and(|default| menu.settings.transcribe.unwrap_or(default))
    })
    .unwrap_or(false)
}

/// True once after each click on "Don't transcribe this call".
pub fn take_skip_request() -> bool {
    with(|menu| std::mem::take(&mut menu.skip_requested)).unwrap_or(false)
}

/// True the first time ever it's called: macOS should be asked for permissions
/// once, up front. Remembered across restarts.
pub fn should_ask_permissions() -> bool {
    with(|menu| {
        let ask = !menu.settings.asked_permissions;
        menu.settings.asked_permissions = true;
        menu.settings.save();
        ask
    })
    .unwrap_or(false)
}

/// The menu bar text. Without "Show title in menu bar" it is only the countdown,
/// or "..." for the logo alone.
fn bar_text(menu: &Menu, now: DateTime<Utc>) -> String {
    if !menu.settings.show_title.unwrap_or(true) {
        return logic::menu_bar_text(&menu.countdown, None);
    }
    let events = menu.events.as_deref().unwrap_or_default();
    let idle = menu.countdown == "...";
    // the countdown to a call within the hour matters more than the current one
    if idle && menu.recording.as_ref().is_some_and(|call| call.adhoc) {
        return "Adhoc call".to_owned();
    }
    // an empty calendar that couldn't be fetched doesn't mean a free day
    let known = menu.events.is_some() && !(events.is_empty() && menu.problems.contains(&Problem::Calendar));
    if idle && known {
        let list = logic::call_list(events, now, &Local);
        // a call that runs over isn't a free day
        if let Some(call) = menu.recording.as_ref().filter(|_| list.today.is_empty()) {
            return menu.titles.get(&call.title);
        }
        if let Some(text) = logic::later_text(&list, now, |title| menu.titles.get(title)) {
            return text;
        }
    }
    let title = menu.next_title.as_ref().map(|title| menu.titles.get(title));
    logic::menu_bar_text(&menu.countdown, title.as_deref())
}

/// Draws the menu bar text from the current state.
fn render() {
    if let Some(text) = with(|menu| bar_text(menu, Utc::now())) {
        tray::set_title(&text);
    }
}

/// The menu's content as JSON; `src/native/tray.m` turns it into menu items.
fn model(menu: &Menu, now: DateTime<Utc>) -> Value {
    let call = |event: &&NextEvent| {
        json!({
            "title": shorten(&event.summary),
            "time": logic::time_range(event.start_time, event.end_time, &Local),
            "url": event.video_link,
        })
    };
    let list = logic::call_list(menu.events.as_deref().unwrap_or_default(), now, &Local);
    let sections: Vec<Value> = [("Now", &list.now), ("Today", &list.today)]
        .into_iter()
        .filter(|(_, calls)| !calls.is_empty())
        .map(|(title, calls)| json!({"title": title, "calls": calls.iter().map(call).collect::<Vec<_>>()}))
        .collect();
    let empty = match (&menu.events, list.today.is_empty()) {
        (None, _) => Some("Loading calendar…"),
        (Some(_), true) => Some("No more calls today"),
        (Some(_), false) => None,
    };
    let transcripts = menu.transcribe_default.map(|default| {
        json!({
            "enabled": menu.settings.transcribe.unwrap_or(default),
            "canSkip": menu.recording.is_some(),
            "last": menu.last_transcript,
            "needsAccessibility": !speakers::accessibility_allowed_now(),
        })
    });
    json!({
        "status": status(menu, now),
        "sections": sections,
        "empty": empty,
        "showTitle": menu.settings.show_title.unwrap_or(true),
        "transcripts": transcripts,
    })
}

/// The line at the top of the menu about recording calls: its text, SF Symbol
/// and smaller second line. Null when there is nothing to say.
fn status(menu: &Menu, now: DateTime<Utc>) -> Value {
    if let Some(call) = &menu.recording {
        json!({"text": "Recording", "symbol": "mic.fill", "detail": shorten(&call.title)})
    } else if let Some(title) = &menu.processing {
        json!({"text": format!("Processing {}", shorten(title)), "symbol": "hourglass"})
    } else if menu.saved.is_some_and(|saved| now - saved < SHOW_SAVED_FOR) {
        json!({"text": "Meeting saved", "symbol": "checkmark.circle"})
    } else {
        Value::Null
    }
}

/// The title cut to [`MAX_TITLE_CHARS`], with "…" if anything was lost.
fn shorten(title: &str) -> String {
    let mut chars = title.chars();
    let mut short: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

/// C callback: the menu's content, to be released with [`free_model`]. Runs on
/// the main thread as the menu opens. Catches panics, as every callback here
/// does, because unwinding into Objective-C would abort the app.
extern "C" fn menu_model() -> *mut c_char {
    let json = std::panic::catch_unwind(|| with(|menu| model(menu, Utc::now()).to_string()));
    json.ok()
        .flatten()
        .and_then(|json| CString::new(json).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

/// C callback: releases a string returned by [`menu_model`].
extern "C" fn free_model(model: *mut c_char) {
    if !model.is_null() {
        // SAFETY: the tray passes back a pointer from `CString::into_raw`, once
        drop(unsafe { CString::from_raw(model) });
    }
}

/// C callback: a click on one of the menu's switches, named by `action`.
extern "C" fn menu_action(action: *const c_char) {
    // SAFETY: the tray passes a valid C string that outlives the call
    let action = unsafe { CStr::from_ptr(action) }.to_string_lossy();
    info!("menu: {action}");
    let result = std::panic::catch_unwind(|| {
        match &*action {
            "toggle-transcribe" => {
                let enabled = transcribing();
                with(|menu| {
                    menu.settings.transcribe = Some(!enabled);
                    menu.settings.save();
                });
            }
            "toggle-title" => {
                with(|menu| {
                    menu.settings.show_title = Some(!menu.settings.show_title.unwrap_or(true));
                    menu.settings.save();
                });
                render();
            }
            "skip-call" => {
                with(|menu| menu.skip_requested = true);
            }
            "allow-accessibility" => speakers::ask_for_accessibility(),
            other => error!("unknown menu action {other:?}"),
        };
    });
    if result.is_err() {
        error!("menu action {action} panicked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(events: Option<Vec<NextEvent>>, transcribe_default: Option<bool>) -> Menu {
        Menu {
            events,
            countdown: "...".to_owned(),
            next_title: None,
            recording: None,
            processing: None,
            saved: None,
            problems: BTreeSet::new(),
            skip_requested: false,
            last_transcript: None,
            settings: Settings::default(),
            transcribe_default,
            titles: ShortTitles::load(None),
        }
    }

    fn ongoing(title: &str, adhoc: bool) -> OngoingCall {
        OngoingCall {
            title: title.to_owned(),
            adhoc,
        }
    }

    #[test]
    fn bar_text_in_a_call() {
        let now = Utc::now();
        let mut menu = menu(Some(vec![]), Some(true));
        menu.recording = Some(ongoing("Google Meet", true));
        assert_eq!(bar_text(&menu, now), "Adhoc call");
        // an imminent call still counts down
        menu.next_title = Some("Standup".to_owned());
        menu.countdown = "17".to_owned();
        assert_eq!(bar_text(&menu, now), "Standup, 17m");
        // a scheduled call that runs over
        menu.countdown = "...".to_owned();
        menu.recording = Some(ongoing("Weekly sync", false));
        assert_eq!(bar_text(&menu, now), "Weekly sync");
        menu.recording = None;
        assert_eq!(bar_text(&menu, now), "Free today");
    }

    #[test]
    fn bar_texts() {
        let now = Utc::now();
        // nothing is known until the calendar has loaded
        assert_eq!(bar_text(&menu(None, None), now), "...");
        let mut menu = menu(Some(vec![]), None);
        assert_eq!(bar_text(&menu, now), "Free today");
        menu.problems.insert(Problem::Calendar);
        assert_eq!(bar_text(&menu, now), "...");
        menu.next_title = Some("Standup".to_owned());
        menu.countdown = "17".to_owned();
        assert_eq!(bar_text(&menu, now), "Standup, 17m");
        menu.settings.show_title = Some(false);
        assert_eq!(bar_text(&menu, now), "17");
        menu.problems.clear();
        menu.countdown = "...".to_owned();
        assert_eq!(bar_text(&menu, now), "...");
    }

    #[test]
    fn model_without_transcripts() {
        let now = Utc::now();
        let loading = model(&menu(None, None), now);
        assert_eq!(loading["empty"], "Loading calendar…");
        assert!(loading["transcripts"].is_null());
        let event = NextEvent {
            start_time: now - TimeDelta::minutes(5),
            end_time: now + TimeDelta::minutes(25),
            summary: "x".repeat(80),
            video_link: "https://meet.google.com/abc".to_owned(),
            attendees: Vec::new(),
            all_day: false,
        };
        let shown = model(&menu(Some(vec![event]), None), now);
        assert_eq!(shown["sections"][0]["title"], "Now");
        assert_eq!(shown["sections"][0]["calls"][0]["url"], "https://meet.google.com/abc");
        let title = shown["sections"][0]["calls"][0]["title"].as_str().unwrap();
        assert_eq!(title.chars().count(), 61);
        assert_eq!(shown["empty"], "No more calls today");
    }

    #[test]
    fn status_line() {
        let now = Utc::now();
        let mut menu = menu(Some(vec![]), Some(true));
        assert!(model(&menu, now)["status"].is_null());
        menu.saved = Some(now - TimeDelta::minutes(4));
        assert_eq!(status(&menu, now)["text"], "Meeting saved");
        assert!(status(&menu, now + TimeDelta::minutes(1)).is_null());
        // a call being processed comes before that, and a new one before both
        menu.processing = Some("Weekly sync".to_owned());
        assert_eq!(status(&menu, now)["text"], "Processing Weekly sync");
        menu.recording = Some(ongoing("Weekly sync", false));
        assert_eq!(status(&menu, now)["text"], "Recording");
        assert_eq!(status(&menu, now)["detail"], "Weekly sync");
    }

    #[test]
    fn model_while_recording() {
        let now = Utc::now();
        let mut menu = menu(Some(vec![]), Some(true));
        menu.recording = Some(ongoing("Weekly sync", false));
        let shown = model(&menu, now);
        assert_eq!(shown["transcripts"]["canSkip"], true);
        assert_eq!(shown["transcripts"]["enabled"], true);
    }
}
