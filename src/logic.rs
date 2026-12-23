//! The pure per-tick decision logic: given the calendar state, the current
//! time, the previous tick's time and call activity, [`step`] decides what the
//! tray shows, whether an alert is due, and how long to sleep. Keeping it
//! pure (no clock, no IO) makes the whole alerting behaviour unit-testable.

use crate::ical::{Cal, NEXT_MAX_AGE_MINUTES, NextEvent};
use crate::{notifications, say};
use chrono::{DateTime, TimeDelta, TimeZone, Timelike, Utc};
use std::{borrow::Cow, time::Duration};
use tracing::{error, info};

/// Idle sleep cap: how long the loop may sleep with nothing coming up.
pub const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(180);

/// The outcome of one [`step`]: everything the main loop must apply.
#[derive(Debug)]
pub struct Step {
    /// Menu bar text: minutes until the next call ("5") or since its start
    /// ("-2"), or "..." when nothing is within the countdown hour.
    pub title: Cow<'static, str>,
    /// An alert due this tick: the event and whole minutes since its start.
    pub alert: Option<(NextEvent, i64)>,
    /// How long to sleep until the next tick.
    pub sleep: Duration,
}

/// Pure per-tick decision. `prev_tick` is the previous invocation's `now`;
/// an alert fires iff its scheduled instant lies in `(prev_tick, now]` -
/// every instant belongs to exactly one tick, so alerts fire exactly once
/// without any dedup state. `dismissed` is the start time of a call the user
/// muted via the tray's "Dismiss" item: all its alerts are suppressed.
pub fn step(
    cal: &Cal,
    now: DateTime<Utc>,
    prev_tick: DateTime<Utc>,
    in_call: bool,
    dismissed: Option<DateTime<Utc>>,
) -> Step {
    Step {
        title: tray_title(cal, now),
        alert: pending_alert(cal, now, prev_tick, in_call, dismissed),
        sleep: sleep_duration(cal, now),
    }
}

/// Sends the notification (and speech, skipped when in a call) for an alert produced by
/// [`step`]. `minutes` is whole minutes since the event started. Not part of
/// `step` so the decision stays pure; may block for seconds while speaking.
/// `voice` is passed to [`say::say`] (`None` uses the macOS `say` command).
pub fn fire_alert(event: &NextEvent, minutes: i64, in_call: bool, voice: Option<&str>) {
    info!(
        "alerting for {:?}, {minutes} minutes after start, in call: {in_call}",
        event.summary
    );
    let started_description: Cow<'static, str> = match minutes {
        0 => "is starting now".into(),
        1 => "started one minute ago, join it now!".into(),
        _ => format!("started {minutes} minutes ago, join it now!").into(),
    };
    notifications::send(
        "Nextcall",
        Some(&format!("Call {started_description}")),
        &event.summary,
        Some(&event.video_link),
    );
    if !in_call {
        let summary = say::tts_friendly(sayevent_summary(event));
        let message = format!(r#"Your call "{summary}" {started_description}"#);
        if let Err(err) = say::say(&message, voice) {
            error!("speech failed: {err:#}");
        }
    }
}

/// The alert whose scheduled instant (start + k minutes, k = 0..10) lies in
/// `(prev_tick, now]`, if any. Only the latest such instant fires (a tick
/// covering several missed instants alerts once); nags after the start alert
/// stop once the user is on the call, and a dismissed call never alerts.
fn pending_alert(
    cal: &Cal,
    now: DateTime<Utc>,
    prev_tick: DateTime<Utc>,
    in_call: bool,
    dismissed: Option<DateTime<Utc>>,
) -> Option<(NextEvent, i64)> {
    let event = cal.next_call.as_ref()?;
    if dismissed == Some(event.start_time) {
        // user hit "Dismiss" for this call: mute its whole alert window
        return None;
    }
    let since_start = now.signed_duration_since(event.start_time);
    if since_start < TimeDelta::zero() {
        // not started: num_minutes() truncates toward zero, so a tick in the
        // final minute before start would otherwise fire the start alert early
        return None;
    }
    // whole minutes since start = k of the latest alert instant at or before now
    let minutes = since_start.num_minutes();
    if minutes >= NEXT_MAX_AGE_MINUTES {
        return None;
    }
    let instant = event.start_time + TimeDelta::minutes(minutes);
    if instant <= prev_tick {
        // a previous tick already covered this instant
        return None;
    }
    if minutes >= 1 && in_call {
        // user is on the call: stop nagging (the start alert always notifies)
        return None;
    }
    Some((event.clone(), minutes))
}

/// The menu bar text: minutes until the next call (rounded to the nearest
/// minute) while it is within an hour, or whole minutes since it started
/// (negative, truncated - matching "started N minutes ago"); else "...".
fn tray_title(cal: &Cal, now: DateTime<Utc>) -> Cow<'static, str> {
    let until_start = cal
        .next_call
        .as_ref()
        .map(|event| event.start_time.signed_duration_since(now));

    match until_start {
        // rounded to the nearest minute; only shown within an hour of the start
        Some(until) if until >= TimeDelta::zero() && until <= TimeDelta::hours(1) => {
            // half a minute more, truncated, is the nearest minute
            (until + TimeDelta::seconds(30)).num_minutes().to_string().into()
        }
        // elapsed minutes truncate (a call 1m59s in "started 1 minute ago",
        // so "-1"); formatted by hand so the first minute shows "-0"
        Some(until) if until < TimeDelta::zero() => format!("-{}", (-until).num_minutes()).into(),
        _ => "...".into(),
    }
}

/// The menu bar text: a short title and the countdown ("Weekly sync, 17m"), or
/// the bare countdown without a title. "..." (idle) stays as it is, because the
/// tray draws it as the logo.
pub fn menu_bar_text(countdown: &str, short_title: Option<&str>) -> String {
    match short_title {
        Some(title) if countdown != "..." => format!("{title}, {countdown}m"),
        _ => countdown.to_owned(),
    }
}

/// The menu bar text when no call is within the countdown hour: today's next
/// call ("Weekly sync, 2h", to the nearest hour) or "Free today". `None` during
/// the day's last call, when neither is right.
pub fn later_text(list: &CallList, now: DateTime<Utc>, short_title: impl Fn(&str) -> String) -> Option<String> {
    if let Some(next) = list.today.first() {
        let minutes = next.start_time.signed_duration_since(now).num_minutes();
        Some(format!("{}, {}h", short_title(&next.summary), (minutes + 30) / 60))
    } else {
        list.now.is_empty().then(|| "Free today".to_owned())
    }
}

/// The calls to list in the tray menu.
#[derive(Debug, Default, PartialEq)]
pub struct CallList<'a> {
    /// Calls between their start and end time.
    pub now: Vec<&'a NextEvent>,
    /// Calls still to start before midnight.
    pub today: Vec<&'a NextEvent>,
}

/// Picks the calls the menu lists from all known ones, earliest first. "Today"
/// ends at midnight in `tz`, the user's time zone. All-day events are left out.
pub fn call_list<'a, Tz: TimeZone>(events: &'a [NextEvent], now: DateTime<Utc>, tz: &Tz) -> CallList<'a> {
    let today = now.with_timezone(tz).date_naive();
    let mut events: Vec<&NextEvent> = events.iter().filter(|e| !e.all_day).collect();
    events.sort_by(|a, b| (a.start_time, &a.summary).cmp(&(b.start_time, &b.summary)));
    // the same call can be in the feed twice, e.g. once per calendar
    events.dedup_by(|a, b| (a.start_time, &a.summary, &a.video_link) == (b.start_time, &b.summary, &b.video_link));
    let mut list = CallList::default();
    for event in events {
        if event.start_time > now {
            if event.start_time.with_timezone(tz).date_naive() == today {
                list.today.push(event);
            }
        } else if event.end_time > now {
            list.now.push(event);
        }
    }
    list
}

/// A call's time as the menu shows it: "11 - 11:45am", "11:30am - 12:15pm".
pub fn time_range<Tz: TimeZone>(start: DateTime<Utc>, end: DateTime<Utc>, tz: &Tz) -> String {
    let (start, end) = (start.with_timezone(tz), end.with_timezone(tz));
    let clock = |t: &DateTime<Tz>| {
        let (_, hour) = t.hour12();
        match t.minute() {
            0 => hour.to_string(),
            minute => format!("{hour}:{minute:02}"),
        }
    };
    let suffix = |t: &DateTime<Tz>| if t.hour12().0 { "pm" } else { "am" };
    // say am/pm once when both ends share it
    let first = if suffix(&start) == suffix(&end) {
        ""
    } else {
        suffix(&start)
    };
    format!("{}{first} - {}{}", clock(&start), clock(&end), suffix(&end))
}

/// How long to sleep until the next instant the loop must act on: the next
/// alert instant, the start (or start - 1h, when the countdown appears), or
/// the next top-of-minute countdown tick. No post-alert adjustment is needed:
/// an instant already covered by `(prev_tick, now]` can never fire again.
fn sleep_duration(cal: &Cal, now: DateTime<Utc>) -> Duration {
    let mut sleep = DEFAULT_CHECK_INTERVAL;
    if let Some(ref event) = cal.next_call {
        let until_start = event.start_time.signed_duration_since(now);
        if until_start > TimeDelta::zero() {
            // upcoming: wake at start, at start - 1h ("..." -> countdown), and
            // at each top-of-minute while the countdown is showing
            let mut until = until_start;
            let hour_before = until_start - TimeDelta::hours(1);
            if hour_before > TimeDelta::zero() {
                until = until.min(hour_before);
            } else {
                let top_of_minute = TimeDelta::seconds(i64::from(60 - now.second()));
                until = until.min(top_of_minute);
            }
            sleep = sleep.min(until.to_std().unwrap_or(Duration::ZERO));
        } else {
            // started: wake at the next minute boundary from start (the next
            // alert instant, which is also when the negative countdown ticks)
            let minutes = (-until_start).num_minutes();
            let next_instant = event.start_time + TimeDelta::minutes(minutes + 1);
            let until = next_instant.signed_duration_since(now);
            sleep = sleep.min(until.to_std().unwrap_or(Duration::ZERO));
        }
    }
    // the floor is load-bearing: waking a hair before a boundary must cost one
    // extra 1s tick, not a busy-loop
    sleep.max(Duration::from_secs(1))
}

/// Left strip `call` and `-` from the event summary
fn sayevent_summary(event: &NextEvent) -> &str {
    let mut summary = event.summary.as_str().trim_start();
    summary = istrip(summary, "call").trim_start();
    summary = istrip(summary, "-").trim_start();
    summary = istrip(summary, ":").trim_start();
    summary
}

fn istrip<'a>(s: &'a str, prefix: &str) -> &'a str {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        &s[prefix.len()..]
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// Pinned reference time: 09:08:00 UTC.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 9, 9, 8, 0).unwrap()
    }

    /// An event starting `minutes_from_now` relative to [`now`].
    fn event(minutes_from_now: i64) -> NextEvent {
        NextEvent {
            start_time: now() + TimeDelta::minutes(minutes_from_now),
            end_time: now() + TimeDelta::minutes(minutes_from_now + 30),
            summary: "standup".to_string(),
            attendees: Vec::new(),
            all_day: false,
            video_link: "https://meet.google.com/abc".to_string(),
        }
    }

    fn cal(minutes_from_now: i64) -> Cal {
        Cal {
            next_call: Some(event(minutes_from_now)),
        }
    }

    fn secs(s: i64) -> TimeDelta {
        TimeDelta::seconds(s)
    }

    #[test]
    fn alert_fires_when_instant_crossed() {
        // event started exactly at `now`; prev tick 5s earlier
        let step = step(&cal(0), now(), now() - secs(5), false, None);
        assert_eq!(step.alert.as_ref().unwrap().1, 0);
    }

    #[test]
    fn alert_does_not_refire_on_next_tick() {
        // prev tick landed exactly on the instant: (prev, now] excludes it
        let start = now() - secs(5);
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: start,
                ..event(0)
            }),
        };
        let step = step(&c, now(), start, false, None);
        assert!(step.alert.is_none());
    }

    #[test]
    fn late_tick_still_fires_crossed_instant() {
        // say-blocked: tick arrives 20s after the +1 minute instant
        let step = step(&cal(-1), now() + secs(20), now() - secs(45), false, None);
        assert_eq!(step.alert.as_ref().unwrap().1, 1);
    }

    #[test]
    fn multiple_crossed_instants_fire_once_with_latest() {
        // a huge gap (laptop asleep) covering the +0..+3 instants: only +3 fires
        let step = step(&cal(-3), now(), now() - TimeDelta::minutes(10), false, None);
        assert_eq!(step.alert.as_ref().unwrap().1, 3);
    }

    #[test]
    fn restart_fires_nothing_then_next_minute() {
        // startup at +2:30: prev_tick == now, nothing fires...
        let step_at_start = step(&cal(-2), now() + secs(30), now() + secs(30), false, None);
        assert!(step_at_start.alert.is_none());
        // ...but the +3 instant fires on the tick that crosses it
        let step_next = step(&cal(-2), now() + secs(62), now() + secs(30), false, None);
        assert_eq!(step_next.alert.as_ref().unwrap().1, 3);
    }

    #[test]
    fn in_call_suppresses_nags_but_not_start() {
        let fired = step(&cal(0), now(), now() - secs(5), true, None);
        assert_eq!(
            fired.alert.as_ref().unwrap().1,
            0,
            "start alert fires despite being in a call"
        );
        let nag = step(&cal(-2), now(), now() - secs(5), true, None);
        assert!(nag.alert.is_none(), "nag suppressed while on the call");
    }

    #[test]
    fn dismissed_call_never_alerts() {
        // start alert and nags are both suppressed for the dismissed call
        let start_alert = step(&cal(0), now(), now() - secs(5), false, Some(event(0).start_time));
        assert!(start_alert.alert.is_none(), "start alert suppressed");
        let nag = step(&cal(-2), now(), now() - secs(5), false, Some(event(-2).start_time));
        assert!(nag.alert.is_none(), "nag suppressed");
        // only alerts are muted: the countdown display is untouched
        assert_eq!(nag.title, "-2");
        // a dismissal for some other call does not suppress this one
        let other = step(&cal(0), now(), now() - secs(5), false, Some(event(-30).start_time));
        assert!(other.alert.is_some(), "other call's dismissal ignored");
    }

    #[test]
    fn no_alert_before_start() {
        // tick 30s before start (the start - 60s top-of-minute wake):
        // truncation toward zero must not fire the start alert early
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() + secs(30),
                ..event(0)
            }),
        };
        let step = step(&c, now(), now() - secs(60), false, None);
        assert!(step.alert.is_none());
    }

    #[test]
    fn no_alerts_after_window() {
        // +10 minutes: outside the 0..10 alert window
        let step = step(&cal(-10), now(), now() - secs(5), false, None);
        assert!(step.alert.is_none());
    }

    #[test]
    fn display_states() {
        assert_eq!(step(&Cal::default(), now(), now(), false, None).title, "...");
        assert_eq!(step(&cal(90), now(), now(), false, None).title, "...");
        // rounds to the nearest minute: 58m40s away shows "59"...
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() + secs(58 * 60 + 40),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).title, "59");
        // ...and 59m20s away shows "59" too (rounded down)
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() + secs(59 * 60 + 20),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).title, "59");
        // elapsed time truncates: 2m36s ago still "started 2 minutes ago"
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() - secs(156),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).title, "-2");
        // ...even 1m59s ago is "-1", and the first minute shows "-0"
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() - secs(119),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).title, "-1");
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() - secs(30),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).title, "-0");
        // call activity doesn't affect the icon (it only gates alerts/speech)
        assert_eq!(step(&cal(-2), now(), now(), true, None).title, "-2");
        assert_eq!(step(&cal(30), now(), now(), true, None).title, "30");
    }

    #[test]
    fn sleep_durations() {
        // nothing upcoming: idle cap
        assert_eq!(
            step(&Cal::default(), now(), now(), false, None).sleep,
            DEFAULT_CHECK_INTERVAL
        );
        // 90s to start: countdown showing, wake at the next top-of-minute
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() + secs(90),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).sleep, Duration::from_secs(60));
        // 30s to start: wake exactly at start
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now() + secs(30),
                ..event(0)
            }),
        };
        assert_eq!(step(&c, now(), now(), false, None).sleep, Duration::from_secs(30));
        // 65 min away: idle cap applies, but the hour-out boundary is never
        // overshot - a later tick at 62 min away sleeps exactly 2 min
        assert_eq!(step(&cal(65), now(), now(), false, None).sleep, DEFAULT_CHECK_INTERVAL);
        assert_eq!(step(&cal(62), now(), now(), false, None).sleep, Duration::from_mins(2));
        // started 2 min ago: wake at the next minute boundary from start (+3)
        assert_eq!(step(&cal(-2), now(), now(), false, None).sleep, Duration::from_secs(60));
        // waking exactly on a boundary: the 1s floor guards zero-length sleeps
        let c = Cal {
            next_call: Some(NextEvent {
                start_time: now(),
                ..event(0)
            }),
        };
        assert!(step(&c, now(), now() - secs(5), false, None).sleep >= Duration::from_secs(1));
    }

    #[test]
    fn menu_bar_texts() {
        assert_eq!(menu_bar_text("17", Some("Weekly sync")), "Weekly sync, 17m");
        assert_eq!(menu_bar_text("-3", Some("Weekly sync")), "Weekly sync, -3m");
        assert_eq!(menu_bar_text("17", None), "17");
        // idle: the tray turns this into the logo, so a title must not be added
        assert_eq!(menu_bar_text("...", Some("Weekly sync")), "...");
    }

    #[test]
    fn later_texts() {
        let text = |events: &[NextEvent]| later_text(&call_list(events, now(), &Utc), now(), str::to_uppercase);
        assert_eq!(text(&[]).unwrap(), "Free today");
        assert_eq!(text(&[event(300), event(61)]).unwrap(), "STANDUP, 1h");
        assert_eq!(text(&[event(89)]).unwrap(), "STANDUP, 1h");
        assert_eq!(text(&[event(90)]).unwrap(), "STANDUP, 2h");
        // tomorrow's call doesn't count
        assert_eq!(text(&[event(24 * 60)]).unwrap(), "Free today");
        // in a call: the next one, or nothing after the last
        assert_eq!(text(&[event(-15), event(120)]).unwrap(), "STANDUP, 2h");
        assert_eq!(text(&[event(-15)]), None);
    }

    /// Names of the calls listed under Now and Today at [`now`] (09:08) in `tz`.
    fn listed<Tz: TimeZone>(events: &[NextEvent], tz: &Tz) -> (Vec<String>, Vec<String>) {
        let list = call_list(events, now(), tz);
        let names = |calls: &[&NextEvent]| calls.iter().map(|e| e.summary.clone()).collect();
        (names(&list.now), names(&list.today))
    }

    /// A call from `start` to `end` minutes from now.
    fn call(name: &str, start: i64, end: i64) -> NextEvent {
        NextEvent {
            summary: name.to_owned(),
            end_time: now() + TimeDelta::minutes(end),
            ..event(start)
        }
    }

    #[test]
    fn call_list_sections() {
        let all_day = NextEvent {
            all_day: true,
            ..call("all day", -60, 600)
        };
        let events = [
            call("later", 60, 90),
            call("long", -180, 30),
            call("overlaps", -5, 25),
            call("over", -60, 0),
            call("tomorrow", 24 * 60, 25 * 60),
            call("soon", 10, 40),
            call("soon", 10, 40), // a duplicate from a second calendar
            all_day,
        ];
        let (in_progress, today) = listed(&events, &Utc);
        assert_eq!(in_progress, ["long", "overlaps"]);
        assert_eq!(today, ["soon", "later"]);
        assert_eq!(listed(&[], &Utc), (vec![], vec![]));
    }

    /// "Today" follows the local date: 14:00 UTC is already tomorrow at +10,
    /// where it is 19:08 now. A call across midnight counts by its start.
    #[test]
    fn call_list_uses_local_midnight() {
        let sydney = FixedOffset::east_opt(10 * 3600).unwrap();
        let events = [
            call("before midnight", 4 * 60 + 50, 5 * 60 + 50),
            call("after midnight", 5 * 60, 6 * 60),
        ];
        assert_eq!(listed(&events, &Utc).1.len(), 2);
        assert_eq!(listed(&events, &sydney).1, ["before midnight"]);
        // still going after midnight: listed under Now
        let crossing = call("crossing", -60, 60);
        let after_midnight = now().with_timezone(&FixedOffset::west_opt(9 * 3600).unwrap());
        assert_eq!(after_midnight.hour(), 0);
        assert_eq!(listed(&[crossing], &after_midnight.timezone()).0, ["crossing"]);
    }

    #[test]
    fn time_ranges() {
        let at = |h, m| Utc.with_ymd_and_hms(2026, 7, 9, h, m, 0).unwrap();
        assert_eq!(time_range(at(11, 0), at(11, 45), &Utc), "11 - 11:45am");
        assert_eq!(time_range(at(12, 15), at(13, 0), &Utc), "12:15 - 1pm");
        assert_eq!(time_range(at(11, 30), at(12, 15), &Utc), "11:30am - 12:15pm");
        assert_eq!(time_range(at(23, 0), at(0, 5), &Utc), "11pm - 12:05am");
    }
}
