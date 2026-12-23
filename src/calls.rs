//! Notices calls and records them.
//!
//! A call is an app that hosts calls using the microphone, plus, for a browser,
//! a window showing one. That covers unscheduled calls and huddles too; the
//! calendar only supplies the title and who was invited. [`Detector`] makes the
//! decisions and is pure; [`run`] feeds it and carries them out.

use anyhow::Result as AnyhowResult;
use chrono::{DateTime, TimeDelta, Utc};
use std::sync::mpsc::Sender;
use std::thread::sleep;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use crate::activity::{self, MicrophoneUser};
use crate::audio::Recording;
use crate::config::Config;
use crate::ical::NextEvent;
use crate::sessions::{Meta, Session, WINDOWS_FILE};
use crate::speakers::{self, App, AxNode, Program, Reading, WindowLog};
use crate::{menu, notifications};

/// Time between checks for a call, and for its end.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// Time between readings of the window during a call.
const READ_EVERY: Duration = Duration::from_millis(250);
/// How long a call must have been seen before recording starts, in seconds.
const START_AFTER: f64 = 3.0;
/// The same for Slack while its window shows no huddle: it also opens the
/// microphone for previews and voice messages. Kept as a fallback, so that a
/// change to Slack doesn't lose huddles altogether.
const START_AFTER_SLACK: f64 = 25.0;
/// How long a call must have been gone before recording stops, in seconds.
/// Covers a dropped connection, or the app changing microphone.
const STOP_AFTER: f64 = 15.0;
/// The same when we can't see the call window and only have the microphone.
const STOP_AFTER_BLIND: f64 = 45.0;
/// Shorter recordings are deleted: a call opened by mistake, a voice message.
const MIN_RECORDING: f64 = 20.0;

/// What can be seen at one moment.
#[expect(clippy::struct_excessive_bools, reason = "independent facts, not states")]
struct Observation {
    /// Seconds on any steady clock.
    now: f64,
    /// The first app that hosts calls and is using the microphone.
    program: Option<&'static Program>,
    /// What its window shows; for a call being recorded, that app's window.
    reading: Option<Reading>,
    /// Whether windows can be read at all.
    can_see: bool,
    /// The calendar has a call for this app now.
    scheduled: bool,
    /// The "Transcribe next call" switch.
    enabled: bool,
    /// The user clicked "Transcribe this call": stop and delete if recording,
    /// or record after all a call they had stopped.
    toggle: bool,
}

/// What to do about it.
#[derive(Debug, PartialEq)]
enum Action {
    Nothing,
    Start(&'static Program),
    /// Stop and transcribe.
    Finish,
    /// Stop and delete.
    Discard,
}

/// A particular call: the app it's in and the meeting's code, if known.
#[derive(Debug, Clone)]
struct Call {
    program: &'static Program,
    key: Option<String>,
    /// When it was last seen.
    seen: f64,
}

impl Call {
    /// Whether the observation still shows this call.
    fn is_alive(&self, o: &Observation) -> bool {
        match &o.reading {
            // the window decides if it's there: another tab can use the microphone
            Some(reading) => reading.in_call && !self.is_other(reading),
            None => o.program == Some(self.program),
        }
    }

    /// Whether the reading is of another meeting in the same app.
    fn is_other(&self, reading: &Reading) -> bool {
        matches!((&self.key, &reading.key), (Some(ours), Some(theirs)) if ours != theirs)
    }
}

/// Decides when to record.
#[derive(Default)]
struct Detector {
    recording: Option<Call>,
    /// The call the user doesn't want transcribed.
    skipped: Option<Call>,
    /// A possible call, and since when it's been there.
    candidate: Option<(&'static Program, f64)>,
}

impl Detector {
    fn step(&mut self, o: &Observation) -> Action {
        if let Some(call) = &mut self.recording {
            if o.toggle {
                self.skipped = self.recording.take();
                return Action::Discard;
            }
            if !o.enabled || o.reading.as_ref().is_some_and(|r| call.is_other(r)) {
                self.recording = None;
                return Action::Finish;
            }
            if call.is_alive(o) {
                call.seen = o.now;
                call.key = call.key.take().or_else(|| o.reading.as_ref()?.key.clone());
            } else if o.now - call.seen > if o.can_see { STOP_AFTER } else { STOP_AFTER_BLIND } {
                self.recording = None;
                return Action::Finish;
            }
            return Action::Nothing;
        }

        if o.toggle {
            // the user wants this call after all: it starts like a new one
            self.skipped = None;
        }
        if let Some(call) = &mut self.skipped {
            if call.is_alive(o) {
                call.seen = o.now;
            } else if o.now - call.seen > STOP_AFTER || o.reading.as_ref().is_some_and(|r| call.is_other(r)) {
                self.skipped = None;
            }
        }
        let is_call = |program: &&Program| match &o.reading {
            Some(reading) => reading.in_call,
            // a browser needs more than the microphone, other apps don't
            None => program.app.is_some() || (!o.can_see && o.scheduled),
        };
        let Some(program) = o
            .program
            .filter(is_call)
            .filter(|_| o.enabled && self.skipped.is_none())
        else {
            self.candidate = None;
            return Action::Nothing;
        };
        match self.candidate {
            Some((candidate, since)) if candidate == program => {
                let unsure = program.app == Some(App::Slack) && o.reading.is_none();
                if o.now - since < if unsure { START_AFTER_SLACK } else { START_AFTER } {
                    return Action::Nothing;
                }
                self.candidate = None;
                self.recording = Some(Call {
                    program,
                    key: o.reading.as_ref().and_then(|r| r.key.clone()),
                    seen: o.now,
                });
                Action::Start(program)
            }
            _ => {
                self.candidate = Some((program, o.now));
                Action::Nothing
            }
        }
    }

    /// Forgets a recording that couldn't be started, and leaves that call alone.
    fn give_up(&mut self) {
        self.skipped = self.recording.take();
    }
}

/// The calendar event a call belongs to: on now or within 10 minutes, with a
/// link to the same meeting or at least the same app. The nearest start wins.
fn find_event<'a>(
    events: &'a [NextEvent],
    now: DateTime<Utc>,
    app: Option<App>,
    key: Option<&str>,
) -> Option<&'a NextEvent> {
    let fits = |event: &&NextEvent| {
        let link = event.video_link.to_lowercase();
        let link_app = [
            ("meet.google.com", App::Meet),
            ("zoom.", App::Zoom),
            ("teams.", App::Teams),
            ("slack.com", App::Slack),
        ]
        .into_iter()
        .find(|(host, _)| link.contains(host))
        .map(|(_, app)| app);
        let same_app = match app {
            Some(app) => link_app == Some(app),
            // a browser whose window we can't see
            None => matches!(link_app, Some(App::Meet | App::Teams)),
        };
        let soon = TimeDelta::minutes(10);
        !event.all_day
            && event.start_time - soon <= now
            && now < event.end_time.max(event.start_time + soon)
            && same_app
            && key.is_none_or(|key| link.contains(key))
    };
    events
        .iter()
        .filter(fits)
        .min_by_key(|event| (event.start_time - now).abs())
}

/// A call being recorded.
struct Active {
    program: &'static Program,
    recording: Recording,
    session: Session,
    log: Option<WindowLog>,
}

/// The call thread: never returns. Finished calls are saved and announced on
/// `finished`, for [`crate::sessions::work`].
pub fn run(config: &Config, finished: &Sender<()>) {
    let started = Instant::now();
    let mut detector = Detector::default();
    let mut active: Option<Active> = None;
    // the app whose window was read, until it's told we're done
    let mut watched: Option<&'static Program> = None;
    loop {
        let users = activity::microphone_users();
        let user = users
            .iter()
            .find_map(|user| Some((user, Program::from_bundle(&user.bundle)?)))
            // stay with the app being recorded if several use the microphone
            .into_iter()
            .chain(active.as_ref().and_then(|a| find_user(&users, a.program)))
            .last();
        let program = active.as_ref().map(|a| a.program).or(user.map(|(_, program)| program));
        let windows = program.filter(|_| menu::transcribing()).and_then(Program::snapshot);
        let read = |windows: &[AxNode]| program?.read(windows, &config.speakers, config.my_name.as_deref());
        let reading = windows.as_deref().and_then(read);
        if windows.is_some() {
            watched = program;
        } else if let Some(program) = watched.take_if(|_| active.is_none()) {
            program.release();
        }

        let events = menu::events();
        let app = reading.as_ref().map(|r| r.app).or(program.and_then(|p| p.app));
        let key = reading.as_ref().and_then(|r| r.key.as_deref());
        let event = program.and_then(|_| find_event(&events, Utc::now(), app, key));
        let action = detector.step(&Observation {
            now: started.elapsed().as_secs_f64(),
            program: user.map(|(_, program)| program),
            can_see: speakers::accessibility_allowed_now(),
            scheduled: event.is_some(),
            enabled: menu::transcribing(),
            toggle: menu::take_call_toggle(),
            reading,
        });
        menu::set_skipped(detector.skipped.is_some());
        match action {
            Action::Nothing => {}
            Action::Start(program) => {
                let microphone = user.map_or(0, |(user, _)| user.device);
                match start(program, app, event, microphone) {
                    Ok(call) => active = Some(call),
                    Err(err) => {
                        error!("recording failed: {err:#}");
                        notifications::send(
                            "Nextcall",
                            Some("This call can't be transcribed"),
                            &format!("{err:#}"),
                            None,
                        );
                        detector.give_up();
                    }
                }
            }
            Action::Finish | Action::Discard => {
                if let Some(call) = active.take() {
                    call.program.release();
                    watched = None;
                    if let Err(err) = stop(call, action == Action::Discard) {
                        error!("saving a recording failed: {err:#}");
                    }
                    let _ = finished.send(());
                }
            }
        }

        match &mut active {
            Some(call) => {
                if let Some((user, _)) = find_user(&users, call.program) {
                    call.recording.use_microphone(user.device);
                }
                watch(call, windows.as_deref());
            }
            None => sleep(CHECK_EVERY),
        }
    }
}

/// The microphone user belonging to `program`.
fn find_user<'a>(
    users: &'a [MicrophoneUser],
    program: &'static Program,
) -> Option<(&'a MicrophoneUser, &'static Program)> {
    let user = users
        .iter()
        .find(|user| Program::from_bundle(&user.bundle) == Some(program))?;
    Some((user, program))
}

/// Logs the call window until the next check is due. `first` is the snapshot
/// that check already took.
fn watch(call: &mut Active, first: Option<&[AxNode]>) {
    let Some(log) = &mut call.log else {
        sleep(CHECK_EVERY);
        return;
    };
    let mut record = |windows: Option<&[AxNode]>| {
        if let Err(err) = log.record(call.recording.elapsed(), windows) {
            warn!("{err:#}");
        }
    };
    record(first);
    let started = Instant::now();
    let mut took = Duration::ZERO;
    while started.elapsed() < CHECK_EVERY {
        // spend at most a third of the time reading, however slow the app is
        sleep(READ_EVERY.max(took * 2));
        let reading = Instant::now();
        let windows = call.program.snapshot();
        took = reading.elapsed();
        record(windows.as_deref());
    }
}

/// Starts recording a call.
fn start(
    program: &'static Program,
    app: Option<App>,
    event: Option<&NextEvent>,
    microphone: u32,
) -> AnyhowResult<Active> {
    let app_name = app.map_or_else(|| "Browser call".to_owned(), |app| app.to_string());
    let now = Utc::now();
    let mut meta = Meta::new(now, program.bundle, &app_name);
    if let Some(event) = event {
        meta.title = Some(event.summary.clone());
        meta.attendees.clone_from(&event.attendees);
    }
    let title = meta.title.clone().unwrap_or_else(|| app_name.clone());
    let session = Session::create(meta)?;
    let recording = match Recording::start(&session.dir, microphone) {
        Ok(recording) => recording,
        Err(err) => {
            session.delete()?;
            return Err(err);
        }
    };
    let log = speakers::accessibility_allowed_now()
        .then(|| WindowLog::create(&session.dir.join(WINDOWS_FILE)))
        .transpose()
        .unwrap_or_else(|err| {
            warn!("speaker names won't be saved: {err:#}");
            None
        });
    info!("recording a call in {app_name}, scheduled: {}", event.is_some());
    menu::set_recording(Some(menu::OngoingCall {
        title,
        adhoc: event.is_none(),
    }));
    Ok(Active {
        program,
        recording,
        session,
        log,
    })
}

/// Ends a recording, deleting it if asked to or if it's too short to matter.
fn stop(call: Active, discard: bool) -> AnyhowResult<()> {
    menu::set_recording(None);
    let seconds = call.recording.elapsed();
    let mut session = call.session;
    let result = call.recording.stop();
    if discard || seconds < MIN_RECORDING {
        info!("deleting a recording of {seconds:.0} s, asked to: {discard}");
        return session.delete();
    }
    info!("recorded a call of {:.0} min", seconds / 60.0);
    session.meta.end = Some(Utc::now());
    session.save()?;
    // even if stopping failed, what was written is worth transcribing
    let finished = result?;
    menu::set_silent(finished.silent_microphone, finished.silent_system);
    for (silent, side, permission) in [
        (
            finished.silent_system,
            "The other side",
            "Screen & System Audio Recording",
        ),
        (finished.silent_microphone, "Your side", "Microphone"),
    ] {
        if silent {
            let title = format!("{side} of your call wasn't recorded");
            let help = format!("Allow Nextcall under System Settings > Privacy & Security > {permission}");
            notifications::send("Nextcall", Some(&title), &help, None);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(bundle: &str) -> &'static Program {
        Program::from_bundle(bundle).unwrap()
    }

    /// A Meet window, joined or not.
    #[expect(clippy::unnecessary_wraps, reason = "every caller needs an `Option`")]
    fn meet(in_call: bool, key: &str) -> Option<Reading> {
        Some(Reading {
            app: App::Meet,
            in_call,
            key: Some(key.to_owned()),
            me: None,
            participants: vec![],
            speaking: vec![],
            muted: None,
        })
    }

    /// An observation of nothing going on.
    fn nothing(now: f64) -> Observation {
        Observation {
            now,
            program: None,
            reading: None,
            can_see: true,
            scheduled: false,
            enabled: true,
            toggle: false,
        }
    }

    fn chrome(now: f64, reading: Option<Reading>) -> Observation {
        Observation {
            program: Some(program("com.google.Chrome")),
            reading,
            ..nothing(now)
        }
    }

    fn zoom(now: f64) -> Observation {
        Observation {
            program: Some(program("us.zoom.xos")),
            ..nothing(now)
        }
    }

    /// A detector that has just started recording at 4 s.
    fn recording(observe: impl Fn(f64) -> Observation) -> Detector {
        let mut detector = Detector::default();
        assert_eq!(detector.step(&observe(0.0)), Action::Nothing);
        assert!(matches!(detector.step(&observe(4.0)), Action::Start(_)));
        detector
    }

    /// An unscheduled Zoom call or huddle needs only the microphone.
    #[test]
    fn desktop_app() {
        let mut detector = recording(zoom);
        assert_eq!(detector.step(&zoom(3000.0)), Action::Nothing);
        // the microphone comes back within the grace period
        assert_eq!(detector.step(&nothing(3010.0)), Action::Nothing);
        assert_eq!(detector.step(&zoom(3012.0)), Action::Nothing);
        assert_eq!(detector.step(&nothing(3020.0)), Action::Nothing);
        assert_eq!(detector.step(&nothing(3030.0)), Action::Finish);
        assert_eq!(detector.step(&nothing(3040.0)), Action::Nothing);
    }

    /// Slack uses the microphone before a huddle is joined. If its window never
    /// shows the huddle, using it for long is taken as one.
    #[test]
    fn slack() {
        let slack = |now, in_call| Observation {
            program: Some(program("com.tinyspeck.slackmacgap")),
            reading: meet(true, "").filter(|_| in_call),
            ..nothing(now)
        };
        let mut detector = Detector::default();
        detector.step(&slack(0.0, false));
        assert_eq!(detector.step(&slack(12.0, false)), Action::Nothing);
        assert!(matches!(detector.step(&slack(14.0, true)), Action::Start(_)));
        let mut detector = Detector::default();
        detector.step(&slack(0.0, false));
        assert!(matches!(detector.step(&slack(26.0, false)), Action::Start(_)));
    }

    #[test]
    fn browser() {
        let mut detector = Detector::default();
        // some other page, then the lobby
        for t in 0..10 {
            assert_eq!(detector.step(&chrome(f64::from(t), None)), Action::Nothing);
            assert_eq!(detector.step(&chrome(f64::from(t), meet(false, "a"))), Action::Nothing);
        }
        let mut detector = recording(|t| chrome(t, meet(true, "a")));
        // looking at another tab hides the call, but not its microphone
        assert_eq!(detector.step(&chrome(500.0, None)), Action::Nothing);
        // the page says the call is over, though something still uses the microphone
        assert_eq!(detector.step(&chrome(502.0, meet(false, "a"))), Action::Nothing);
        assert_eq!(detector.step(&chrome(520.0, meet(false, "a"))), Action::Finish);
    }

    #[test]
    fn back_to_back_calls() {
        let mut detector = recording(|t| chrome(t, meet(true, "a")));
        assert_eq!(detector.step(&chrome(100.0, meet(true, "b"))), Action::Finish);
        assert_eq!(detector.step(&chrome(102.0, meet(true, "b"))), Action::Nothing);
        assert!(matches!(
            detector.step(&chrome(106.0, meet(true, "b"))),
            Action::Start(_)
        ));
    }

    /// A skipped call stays skipped until it ends or another starts.
    #[test]
    fn skipping() {
        let mut detector = recording(|t| chrome(t, meet(true, "a")));
        let skip = Observation {
            toggle: true,
            ..chrome(100.0, meet(true, "a"))
        };
        assert_eq!(detector.step(&skip), Action::Discard);
        for t in 101..200 {
            assert_eq!(detector.step(&chrome(f64::from(t), meet(true, "a"))), Action::Nothing);
        }
        detector.step(&chrome(200.0, meet(true, "b")));
        assert!(matches!(
            detector.step(&chrome(204.0, meet(true, "b"))),
            Action::Start(_)
        ));

        let mut detector = recording(zoom);
        assert_eq!(
            detector.step(&Observation {
                toggle: true,
                ..zoom(10.0)
            }),
            Action::Discard
        );
        assert_eq!(detector.step(&zoom(20.0)), Action::Nothing);
        detector.step(&nothing(40.0));
        detector.step(&zoom(60.0));
        assert!(matches!(detector.step(&zoom(64.0)), Action::Start(_)));
    }

    /// A second click records the rest of a call that was stopped.
    #[test]
    fn resuming() {
        let mut detector = recording(zoom);
        let click = |t| Observation {
            toggle: true,
            ..zoom(t)
        };
        assert_eq!(detector.step(&click(10.0)), Action::Discard);
        assert_eq!(detector.step(&zoom(20.0)), Action::Nothing);
        assert_eq!(detector.step(&click(30.0)), Action::Nothing);
        assert!(detector.skipped.is_none());
        assert!(matches!(detector.step(&zoom(34.0)), Action::Start(_)));
    }

    #[test]
    fn switched_off() {
        let off = |t| Observation {
            enabled: false,
            ..zoom(t)
        };
        let mut detector = recording(zoom);
        assert_eq!(detector.step(&off(10.0)), Action::Finish);
        assert_eq!(detector.step(&off(20.0)), Action::Nothing);
        assert_eq!(detector.step(&off(30.0)), Action::Nothing);
    }

    /// Without Accessibility a browser call must be in the calendar.
    #[test]
    fn blind_browser() {
        let blind = |t, scheduled| Observation {
            can_see: false,
            scheduled,
            ..chrome(t, None)
        };
        let mut detector = Detector::default();
        detector.step(&blind(0.0, false));
        assert_eq!(detector.step(&blind(10.0, false)), Action::Nothing);
        recording(|t| blind(t, true));
    }

    #[test]
    fn events() {
        let now = Utc::now();
        let event = |start: i64, end: i64, link: &str| NextEvent {
            start_time: now + TimeDelta::minutes(start),
            end_time: now + TimeDelta::minutes(end),
            summary: format!("{start} {link}"),
            video_link: link.to_owned(),
            attendees: vec![],
            all_day: false,
        };
        let events = [
            event(-50, 10, "https://meet.google.com/aaa-bbbb-ccc"),
            event(2, 30, "https://meet.google.com/ddd-eeee-fff"),
            event(-5, 30, "https://example.zoom.us/j/1"),
            event(30, 60, "https://example.zoom.us/j/2"),
        ];
        let find = |app, key| find_event(&events, now, app, key).map(|e| e.start_time - now);
        let minutes = |m| Some(TimeDelta::minutes(m));
        assert_eq!(find(Some(App::Meet), Some("aaa-bbbb-ccc")), minutes(-50));
        assert_eq!(find(Some(App::Meet), None), minutes(2));
        // an unscheduled meeting isn't given another's title
        assert_eq!(find(Some(App::Meet), Some("xxx-yyyy-zzz")), None);
        assert_eq!(find(Some(App::Zoom), None), minutes(-5));
        assert_eq!(find(Some(App::Slack), None), None);
        assert_eq!(find(None, None), minutes(2));
    }
}
