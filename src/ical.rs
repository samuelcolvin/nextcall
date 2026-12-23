//! The calendar: downloads the iCal feed, expands repeating events and picks the
//! next call with a video link.

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use ical::IcalParser;
use ical::parser::ical::component::IcalEvent;
use ical::property::Property;
use reqwest::blocking;
use std::collections::HashMap;
use std::fmt;
use std::io::BufReader;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// A concrete occurrence of a calendar event with a video link.
#[derive(Debug, Clone, PartialEq)]
pub struct NextEvent {
    pub start_time: DateTime<Utc>,
    /// Scheduled end; [`DEFAULT_DURATION`] after the start if the feed gives none.
    pub end_time: DateTime<Utc>,
    pub summary: String,
    pub video_link: String,
    /// Names of the people invited, without rooms and those who declined.
    pub attendees: Vec<String>,
    /// Starts on a date rather than at a time. These still alert (at midnight
    /// UTC) but are left out of the menu's list of calls.
    pub all_day: bool,
}

/// What the rest of the app needs from the calendar right now.
#[derive(Debug, Clone, Default)]
pub struct Cal {
    /// Earliest event that is upcoming or started <10 min ago; drives the
    /// countdown, the status line and the alerts.
    pub next_call: Option<NextEvent>,
}

/// Human-readable one-liner for the log, e.g. `next call "standup" at 2026-07-09T09:00Z`.
impl fmt::Display for Cal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.next_call {
            Some(event) => write!(
                f,
                "next call {:?} at {}",
                event.summary,
                event.start_time.format("%Y-%m-%dT%H:%MZ")
            ),
            None => write!(f, "no upcoming call"),
        }
    }
}

/// Why a calendar fetch failed; [`CalendarFeed::get`] returns this alongside
/// the (stale) calendar state so the caller can surface it.
#[derive(Debug)]
pub enum CalendarError {
    // for any status code > 400, should be `{status}: {text}`
    HttpStatus(String),
    // invalid ics file,
    InvalidFormat(String),
    // Other network errors
    NetworkError(String),
}

impl CalendarError {
    /// Short human-readable category, used to prefix the fetch-error log line.
    pub fn subtitle(&self) -> &'static str {
        match self {
            Self::HttpStatus(_) => "HTTP error fetching calendar",
            Self::InvalidFormat(_) => "Invalid ical response",
            Self::NetworkError(_) => "Network error fetching calendar",
        }
    }
}

impl fmt::Display for CalendarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpStatus(err) | Self::InvalidFormat(err) | Self::NetworkError(err) => write!(f, "{err}"),
        }
    }
}

/// Alert window: events that started less than this many minutes ago still
/// count as `next_call`, so alerts can fire (one per minute since start).
pub const NEXT_MAX_AGE_MINUTES: i64 = 10;

/// Parse-time lookback: occurrences up to this old are kept as candidates.
/// Generously exceeds [`NEXT_MAX_AGE_MINUTES`] plus the worst-case cache age,
/// so per-tick selection never misses a recently started event.
const LOOKBACK_MINUTES: i64 = 60;

/// How many upcoming occurrences of a recurring event to consider. 2 covers
/// the "one in progress + the next one upcoming" case (e.g. a daily standup).
const RECURRING_OCCURRENCE_LIMIT: u16 = 2;

/// Every occurrence within this long is kept as well, however many there are,
/// so the menu can list all of today's repeats of an event.
const TODAY_WINDOW: TimeDelta = TimeDelta::hours(25);

/// Cap on occurrences within [`TODAY_WINDOW`], in case of a minutely rule.
const TODAY_OCCURRENCE_LIMIT: u16 = 100;

/// Length assumed for an event with no end time.
const DEFAULT_DURATION: TimeDelta = TimeDelta::minutes(30);

/// Cache TTL while `next_call` starts (or started) within 10 minutes: refetch
/// often enough to catch a meeting moved or cancelled at the last minute.
const NEAR_EVENT_TTL: Duration = Duration::from_secs(60);

/// Cache TTL otherwise; also how often a fetch failure is re-reported.
const IDLE_TTL: Duration = Duration::from_secs(180);

/// Slack on the expiry check: a cache expiring within this margin of a fetch
/// attempt is refreshed now rather than a whole sleep later. Without it the
/// TTL phase-slips against the tick cadence (expiry lands seconds after an
/// attempt) and the effective fetch interval doubles. Covers main's
/// FETCH_LEAD plus fetch latency and scheduling jitter.
const EXPIRY_SLACK: Duration = Duration::from_secs(15);

/// The calendar feed: owns the URL and an internal cache of expanded event
/// occurrences, so the main loop can call [`CalendarFeed::fetch`] every tick
/// (possibly every few seconds) while the network is hit at most once per TTL.
pub struct CalendarFeed {
    url: String,
    /// Expanded occurrences from the last successful fetch.
    candidates: Vec<NextEvent>,
    /// When the cache expires and the next `get` fetches again.
    expires: Instant,
}

impl CalendarFeed {
    /// A feed whose cache is empty and already expired: the first [`Self::fetch`] fetches.
    pub fn new(url: String) -> Self {
        Self {
            url,
            candidates: Vec::new(),
            expires: Instant::now(),
        }
    }

    /// Refreshes the cache if it has expired, returning any fetch error. On
    /// failure the stale candidates are kept; the expiry is bumped either
    /// way, so a persistent outage surfaces one error per TTL rather than one
    /// per tick. Read the resulting state with [`Self::cal`].
    ///
    /// Returns `true` if there was a fetch error.
    pub fn fetch(&mut self, now: DateTime<Utc>) -> bool {
        let fetch_start = Instant::now();
        let should_fetch = fetch_start + EXPIRY_SLACK >= self.expires;
        if should_fetch {
            let mut fetch_error = None;
            match fetch_candidates(&self.url, now) {
                Ok(candidates) => self.candidates = candidates,
                Err(e) => fetch_error = Some(e),
            }
            let cal = self.cal(now);
            let near_event = cal
                .next_call
                .as_ref()
                .is_some_and(|e| e.start_time.signed_duration_since(now) < TimeDelta::minutes(NEXT_MAX_AGE_MINUTES));
            self.expires = fetch_start + if near_event { NEAR_EVENT_TTL } else { IDLE_TTL };
            if let Some(err) = &fetch_error {
                warn!("{}: {}", err.subtitle(), err);
            } else {
                info!(
                    "fetched calendar in {:.2}s, {}",
                    fetch_start.elapsed().as_secs_f64(),
                    cal
                );
            }
            fetch_error.is_some()
        } else {
            false
        }
    }

    /// Every cached call from roughly an hour ago onwards, in no particular
    /// order, for the menu's list and for matching a call to its event.
    pub fn events(&self) -> &[NextEvent] {
        &self.candidates
    }

    /// Pure window selection: `next_call` is the earliest candidate that is
    /// upcoming or started within the last [`NEXT_MAX_AGE_MINUTES`].
    pub fn cal(&self, now: DateTime<Utc>) -> Cal {
        let next_call = self
            .candidates
            .iter()
            // positive duration = the candidate started that long ago
            .filter(|c| now.signed_duration_since(c.start_time).num_minutes() <= NEXT_MAX_AGE_MINUTES)
            .min_by_key(|c| c.start_time)
            .cloned();
        Cal { next_call }
    }
}

/// Downloads the feed and expands it into candidate occurrences.
fn fetch_candidates(url: &str, now: DateTime<Utc>) -> Result<Vec<NextEvent>, CalendarError> {
    let response = blocking::get(url).map_err(|e| CalendarError::NetworkError(e.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        let status_text = response.text().unwrap_or_default();
        return Err(CalendarError::HttpStatus(format!("{status}: {status_text}")));
    }

    let content = response
        .bytes()
        .map_err(|e| CalendarError::NetworkError(e.to_string()))?;

    parse_candidates(content.as_ref(), now)
}

/// Parses raw iCal bytes into candidate occurrences: every event occurrence
/// with a video link from `now - 60min` onward or still going (RRULE-expanded, with
/// overridden and cancelled instances removed). No window selection here -
/// that happens per tick in [`CalendarFeed::cal`].
fn parse_candidates(content: &[u8], now: DateTime<Utc>) -> Result<Vec<NextEvent>, CalendarError> {
    let parser = IcalParser::new(BufReader::new(content));

    // Collect all events first: override instances (RECURRENCE-ID) must be
    // known before their master's rule is expanded, wherever they appear.
    let mut all_events: Vec<IcalEvent> = Vec::new();
    for calendar in parser {
        match calendar {
            Ok(cal) => all_events.extend(cal.events),
            Err(e) => return Err(CalendarError::InvalidFormat(e.to_string())),
        }
    }

    // Occurrences superseded by an override instance, keyed by the master's
    // UID: the rule still generates them, but the override is the truth
    // (it is also in `all_events`, so it competes as a candidate itself).
    let mut overridden: HashMap<String, Vec<DateTime<Utc>>> = HashMap::new();
    for event in &all_events {
        if let (Some(uid), Some(recurrence_id)) = (
            get_property(event, "UID"),
            extract_datetime_property(event, "RECURRENCE-ID"),
        ) {
            overridden.entry(uid).or_default().push(recurrence_id);
        }
    }

    let mut candidates = Vec::new();
    for event in &all_events {
        // Cancelled events (and cancelled single occurrences) stay in the feed
        if get_property(event, "STATUS").as_deref() == Some("CANCELLED") {
            continue;
        }
        let Some(video_link) = get_video_link(event) else {
            continue;
        };
        let duration = event_duration(event);
        // keep a long call for as long as it runs
        let lookback = duration.max(TimeDelta::minutes(LOOKBACK_MINUTES));
        for start_time in occurrences(event, now - lookback, now, &overridden) {
            if start_time < now - lookback {
                continue;
            }
            candidates.push(NextEvent {
                start_time,
                end_time: start_time + duration,
                summary: get_event_summary(event).unwrap_or_else(|| "Unknown".to_string()),
                video_link: video_link.clone(),
                attendees: attendees(event),
                all_day: is_all_day(event),
            });
        }
    }
    Ok(candidates)
}

/// The concrete start times of an event that could matter now: the single
/// DTSTART for a one-off event, or the expanded occurrences from `since`
/// onwards of a recurring one.
fn occurrences(
    event: &IcalEvent,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    overridden: &HashMap<String, Vec<DateTime<Utc>>>,
) -> Vec<DateTime<Utc>> {
    if get_property(event, "RRULE").is_none() {
        return extract_datetime(event).into_iter().collect();
    }
    let superseded = get_property(event, "UID")
        .and_then(|uid| overridden.get(&uid).cloned())
        .unwrap_or_default();
    expand_rrule(event, since, now)
        .into_iter()
        .filter(|start| !superseded.contains(start))
        .collect()
}

/// Expands a recurring event's rule to concrete occurrences from `since`
/// onwards: all within [`TODAY_WINDOW`], and at least the next
/// [`RECURRING_OCCURRENCE_LIMIT`]. EXDATEs are honoured by the `rrule` crate;
/// returns empty (with a warning) on unparsable rules.
fn expand_rrule(event: &IcalEvent, since: DateTime<Utc>, now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    // The rrule crate parses raw iCalendar lines, so reconstruct the
    // recurrence-related lines of this event.
    let source = event
        .properties
        .iter()
        .filter(|p| ["DTSTART", "RRULE", "EXDATE", "RDATE"].contains(&p.name.as_str()))
        .map(property_line)
        .collect::<Vec<_>>()
        .join("\n");

    let rrule_set: rrule::RRuleSet = match source.parse() {
        Ok(set) => set,
        Err(e) => {
            warn!("ignoring unparsable recurrence for {:?}: {e}", get_event_summary(event));
            return Vec::new();
        }
    };

    let rrule_set = rrule_set.after(since.with_timezone(&rrule::Tz::UTC));
    let mut dates = rrule_set.clone().all(RECURRING_OCCURRENCE_LIMIT).dates;
    let window_end = (now + TODAY_WINDOW).with_timezone(&rrule::Tz::UTC);
    dates.extend(rrule_set.before(window_end).all(TODAY_OCCURRENCE_LIMIT).dates);
    dates.sort_unstable();
    dates.dedup();
    dates.into_iter().map(|d| d.with_timezone(&Utc)).collect()
}

/// Reconstructs a property's raw iCalendar line (`NAME;PARAM=VAL:VALUE`); the
/// `rrule` crate consumes raw lines rather than pre-parsed properties.
fn property_line(prop: &Property) -> String {
    let mut line = prop.name.clone();
    for (key, values) in prop.params.iter().flatten() {
        line.push(';');
        line.push_str(key);
        line.push('=');
        line.push_str(&values.join(","));
    }
    line.push(':');
    if let Some(ref value) = prop.value {
        line.push_str(value);
    }
    line
}

/// The event's literal start time (DTSTART), ignoring any recurrence rule.
fn extract_datetime(event: &IcalEvent) -> Option<DateTime<Utc>> {
    extract_datetime_property(event, "DTSTART")
}

/// How long the event lasts, from DTEND or DURATION; [`DEFAULT_DURATION`] if
/// neither is there or they make no sense.
fn event_duration(event: &IcalEvent) -> TimeDelta {
    let from_end = || {
        let end = extract_datetime_property(event, "DTEND")?;
        Some(end - extract_datetime(event)?)
    };
    from_end()
        .or_else(|| parse_duration(&get_property(event, "DURATION")?))
        .filter(|duration| *duration > TimeDelta::zero())
        .unwrap_or(DEFAULT_DURATION)
}

/// Parses an RFC 5545 duration such as `PT1H30M`, `P1D` or `P2W`.
fn parse_duration(value: &str) -> Option<TimeDelta> {
    let mut total = TimeDelta::zero();
    let mut number = String::new();
    for c in value.trim_start_matches('+').strip_prefix('P')?.chars() {
        let unit = match c {
            '0'..='9' => {
                number.push(c);
                continue;
            }
            'T' => continue,
            'W' => TimeDelta::weeks(1),
            'D' => TimeDelta::days(1),
            'H' => TimeDelta::hours(1),
            'M' => TimeDelta::minutes(1),
            'S' => TimeDelta::seconds(1),
            _ => return None,
        };
        total += unit * number.parse().ok()?;
        number.clear();
    }
    Some(total)
}

/// True if DTSTART is a date with no time.
fn is_all_day(event: &IcalEvent) -> bool {
    get_property(event, "DTSTART").is_some_and(|value| !value.contains('T'))
}

/// Names of the people invited to the event, skipping rooms and anyone who declined.
fn attendees(event: &IcalEvent) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for prop in event.properties.iter().filter(|p| p.name == "ATTENDEE") {
        let param = |name: &str| {
            let (_, values) = prop.params.iter().flatten().find(|(key, _)| key == name)?;
            values.first().map(String::as_str)
        };
        if param("PARTSTAT") == Some("DECLINED") || matches!(param("CUTYPE"), Some("RESOURCE" | "ROOM")) {
            continue;
        }
        let email = prop.value.as_deref().unwrap_or_default();
        let email = email.strip_prefix("mailto:").unwrap_or(email);
        // Google puts the address in CN when it knows no name
        let name = match param("CN").map(|cn| cn.trim_matches('"').trim()) {
            Some(cn) if !cn.is_empty() && !cn.contains('@') => cn.to_owned(),
            _ => name_from_email(email),
        };
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// A readable name from an address: "priya.shah@example.com" → "Priya Shah".
fn name_from_email(email: &str) -> String {
    let local = email.split(['@', '+']).next().unwrap_or_default();
    let words = local.split(['.', '_', '-']).filter(|word| !word.is_empty());
    let capitalised = words.map(|word| {
        let mut chars = word.chars();
        let first = chars.next().map(char::to_uppercase).into_iter().flatten();
        first.chain(chars).collect::<String>()
    });
    capitalised.collect::<Vec<_>>().join(" ")
}

/// Parses a datetime property (DTSTART, RECURRENCE-ID, ...) into UTC,
/// handling `TZID=` parameters, `...Z` UTC values and date-only values.
fn extract_datetime_property(event: &IcalEvent, name: &str) -> Option<DateTime<Utc>> {
    let dtstart_property = event.properties.iter().find(|p| p.name == name)?;
    let value = dtstart_property.value.as_ref()?;

    // Check if there's a TZID parameter
    let tzid = dtstart_property.params.as_ref().and_then(|params| {
        params.iter().find_map(|(key, values)| {
            if key == "TZID" && !values.is_empty() {
                Some(values[0].as_str())
            } else {
                None
            }
        })
    });

    // Clean the datetime string
    let cleaned = value.replace(['-', ':'], "");

    // Handle timezone-aware datetime
    if let Some(tz_name) = tzid {
        // Parse timezone: YYYYMMDDTHHMMSS
        if cleaned.contains('T') && cleaned.len() >= 15 {
            let dt_str = &cleaned[..15]; // Take YYYYMMDDTHHMMSS
            if let Ok(naive_dt) = chrono::NaiveDateTime::parse_from_str(dt_str, "%Y%m%dT%H%M%S") {
                // Parse the timezone
                if let Ok(tz) = Tz::from_str(tz_name) {
                    // Convert to UTC
                    if let Some(local_dt) = tz.from_local_datetime(&naive_dt).earliest() {
                        return Some(local_dt.with_timezone(&Utc));
                    }
                }
            }
        }
        return None;
    }

    // Handle UTC datetime (ends with Z)
    if cleaned.contains('T') && cleaned.ends_with('Z') {
        // Format: 20231225T120000Z
        let dt_str = cleaned.trim_end_matches('Z');
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(dt_str, "%Y%m%dT%H%M%S") {
            return Some(DateTime::from_naive_utc_and_offset(dt, Utc));
        }
    }

    // Handle date only (no time)
    if cleaned.len() == 8 {
        // Format: 20231225 (date only)
        if let Ok(date) = chrono::NaiveDate::parse_from_str(&cleaned, "%Y%m%d") {
            let dt = date.and_hms_opt(0, 0, 0)?;
            return Some(DateTime::from_naive_utc_and_offset(dt, Utc));
        }
    }

    None
}

fn get_property(event: &IcalEvent, name: &str) -> Option<String> {
    event
        .properties
        .iter()
        .find(|p| p.name == name)
        .and_then(|p| p.value.as_deref())
        .map(unescape_text)
}

/// Undo RFC 5545 TEXT escaping (`\,` `\;` `\\` `\n`/`\N`), which the `ical`
/// crate leaves in place - otherwise summaries render as "Bill\, Samuel".
/// Safe on URI-valued properties too: URIs never contain backslashes.
fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                // covers `\,` `\;` `\\`; an invalid escape keeps the char
                Some(escaped) => out.push(escaped),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn get_event_summary(event: &IcalEvent) -> Option<String> {
    get_property(event, "SUMMARY")
}

fn get_video_link(event: &IcalEvent) -> Option<String> {
    // Check for X-GOOGLE-CONFERENCE property (Google Calendar)
    if let Some(url) = get_property(event, "X-GOOGLE-CONFERENCE")
        && url.starts_with("http")
    {
        return Some(url);
    }

    // Check for URL property (Zoom, Teams, etc.)
    if let Some(url) = get_property(event, "URL")
        && url.starts_with("http")
    {
        return Some(url);
    }

    // Check location field
    if let Some(location) = get_property(event, "LOCATION")
        && location.starts_with("http")
    {
        return Some(location);
    }

    // Check description for meeting links
    if let Some(description) = get_property(event, "DESCRIPTION") {
        // Look for common video conferencing URLs
        for line in description.lines() {
            // Check if line contains a video conferencing URL
            if line.contains("zoom.us") || line.contains("meet.google.com") || line.contains("teams.microsoft.com") {
                // Extract the URL from the line
                if let Some(start) = line.find("http") {
                    let url_part = &line[start..];
                    // Find the end of the URL (space, newline, or end of string)
                    let end = url_part.find(|c: char| c.is_whitespace()).unwrap_or(url_part.len());
                    return Some(url_part[..end].to_string());
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned "now" for deterministic window arithmetic: 09:08 UTC.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 9, 9, 8, 0).unwrap()
    }

    fn feed(events: &str) -> String {
        format!("BEGIN:VCALENDAR\nVERSION:2.0\n{events}END:VCALENDAR\n")
    }

    fn parse(events: &str) -> Cal {
        let calendar_feed = CalendarFeed {
            url: String::new(),
            candidates: parse_candidates(feed(events).as_bytes(), now()).unwrap(),
            expires: Instant::now(),
        };
        calendar_feed.cal(now())
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    const LINK: &str = "LOCATION:https://meet.google.com/abc-defg-hij\n";

    #[test]
    fn one_off_upcoming_event() {
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T100000Z\nSUMMARY:one-off\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().start_time, utc(2026, 7, 9, 10, 0));
    }

    #[test]
    fn summary_unescapes_rfc5545_text() {
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T100000Z\nSUMMARY:Bill\\, Samuel \\; co\\\\ two\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().summary, r"Bill, Samuel ; co\ two");
    }

    #[test]
    fn event_without_video_link_ignored() {
        let cal = parse("BEGIN:VEVENT\nDTSTART:20260709T100000Z\nSUMMARY:no link\nEND:VEVENT\n");
        assert!(cal.next_call.is_none());
    }

    #[test]
    fn recurring_event_started_8_minutes_ago() {
        // daily standup since July 1st; today's occurrence started at 09:00
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260701T090000Z\nRRULE:FREQ=DAILY\nSUMMARY:standup\nUID:a@x\n{LINK}END:VEVENT\n"
        ));
        let next = cal.next_call.unwrap();
        assert_eq!(next.start_time, utc(2026, 7, 9, 9, 0));
        assert_eq!(next.summary, "standup");
    }

    #[test]
    fn recurring_event_with_tzid() {
        // 11:00 Amsterdam == 09:00 UTC in July (CEST), weekdays only:
        // today's occurrence started 8 minutes before the pinned `now`
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART;TZID=Europe/Amsterdam:20260708T110000\nRRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\nSUMMARY:eu standup\nUID:b@x\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().start_time, utc(2026, 7, 9, 9, 0));
    }

    #[test]
    fn old_recurring_occurrence_skipped() {
        // started 68 minutes ago: too old for the next_call window, so the
        // next occurrence (tomorrow) is surfaced instead
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART;TZID=Europe/Amsterdam:20260708T100000\nRRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\nSUMMARY:eu standup\nUID:b@x\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().start_time, utc(2026, 7, 10, 8, 0));
    }

    #[test]
    fn exdate_skips_occurrence() {
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260701T090000Z\nRRULE:FREQ=DAILY\nEXDATE:20260709T090000Z\nSUMMARY:standup\nUID:c@x\n{LINK}END:VEVENT\n"
        ));
        // today's occurrence removed; next is tomorrow's
        assert_eq!(cal.next_call.unwrap().start_time, utc(2026, 7, 10, 9, 0));
    }

    #[test]
    fn overridden_occurrence_replaced_by_instance() {
        // today's 09:00 occurrence was moved to 14:00 via an override instance
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260701T090000Z\nRRULE:FREQ=DAILY\nSUMMARY:standup\nUID:d@x\n{LINK}END:VEVENT\n\
             BEGIN:VEVENT\nDTSTART:20260709T140000Z\nRECURRENCE-ID:20260709T090000Z\nSUMMARY:standup (moved)\nUID:d@x\n{LINK}END:VEVENT\n"
        ));
        // the generated 09:00 occurrence is suppressed; the moved instance wins
        assert_eq!(cal.next_call.unwrap().start_time, utc(2026, 7, 9, 14, 0));
    }

    #[test]
    fn cancelled_event_ignored() {
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T100000Z\nSTATUS:CANCELLED\nSUMMARY:cancelled\n{LINK}END:VEVENT\n"
        ));
        assert!(cal.next_call.is_none());
    }

    #[test]
    fn started_event_ages_out_in_favour_of_later_one() {
        // meeting started 30 min ago plus one later today
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T083800Z\nSUMMARY:current\n{LINK}END:VEVENT\n\
             BEGIN:VEVENT\nDTSTART:20260709T150000Z\nSUMMARY:later\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().summary, "later");
    }

    #[test]
    fn next_call_window_boundary() {
        // started exactly 10 minutes ago: still next_call
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T085800Z\nSUMMARY:ten\n{LINK}END:VEVENT\n"
        ));
        assert_eq!(cal.next_call.unwrap().summary, "ten");

        // started 11 minutes ago: no longer next_call
        let cal = parse(&format!(
            "BEGIN:VEVENT\nDTSTART:20260709T085700Z\nSUMMARY:eleven\n{LINK}END:VEVENT\n"
        ));
        assert!(cal.next_call.is_none());
    }

    /// All candidates of a feed, sorted by start.
    fn candidates(events: &str) -> Vec<NextEvent> {
        let mut all = parse_candidates(feed(events).as_bytes(), now()).unwrap();
        all.sort_by_key(|e| e.start_time);
        all
    }

    #[test]
    fn end_times() {
        let event = |end: &str| {
            let events = format!("BEGIN:VEVENT\nDTSTART:20260709T100000Z\n{end}SUMMARY:x\n{LINK}END:VEVENT\n");
            candidates(&events)[0].end_time
        };
        assert_eq!(event("DTEND:20260709T104500Z\n"), utc(2026, 7, 9, 10, 45));
        assert_eq!(event("DURATION:PT1H30M\n"), utc(2026, 7, 9, 11, 30));
        // missing, or before the start: assume half an hour
        assert_eq!(event(""), utc(2026, 7, 9, 10, 30));
        assert_eq!(event("DTEND:20260709T090000Z\n"), utc(2026, 7, 9, 10, 30));
        assert_eq!(parse_duration("P1DT2H"), Some(TimeDelta::hours(26)));
        assert_eq!(parse_duration("nonsense"), None);
    }

    /// A call that started 3 hours ago is kept while it runs, but never alerts.
    #[test]
    fn long_call_kept_until_it_ends() {
        let events = |end: &str| {
            format!(
                "BEGIN:VEVENT\nDTSTART:20260709T060000Z\nDTEND:{end}\nRRULE:FREQ=WEEKLY\nSUMMARY:x\nUID:l@x\n{LINK}END:VEVENT\n"
            )
        };
        assert_eq!(
            candidates(&events("20260709T100000Z"))[0].start_time,
            utc(2026, 7, 9, 6, 0)
        );
        assert!(parse(&events("20260709T100000Z")).next_call.unwrap().start_time > now());
        assert_eq!(
            candidates(&events("20260709T070000Z"))[0].start_time,
            utc(2026, 7, 16, 6, 0)
        );
    }

    /// An hourly event lists every repeat for the next day, not just two.
    #[test]
    fn all_of_todays_repeats() {
        let events = format!(
            "BEGIN:VEVENT\nDTSTART:20260701T093000Z\nDTEND:20260701T094500Z\nRRULE:FREQ=HOURLY\nSUMMARY:x\nUID:h@x\n{LINK}END:VEVENT\n"
        );
        let starts: Vec<_> = candidates(&events).iter().map(|e| e.start_time).collect();
        assert_eq!(starts.first(), Some(&utc(2026, 7, 9, 8, 30)));
        assert_eq!(starts.last(), Some(&utc(2026, 7, 10, 9, 30)));
        assert_eq!(starts.len(), 26);
    }

    #[test]
    fn attendee_names() {
        let events = format!(
            "BEGIN:VEVENT\nDTSTART:20260709T100000Z\nSUMMARY:x\n{LINK}\
             ATTENDEE;CUTYPE=INDIVIDUAL;PARTSTAT=ACCEPTED;CN=Ana Ruiz:mailto:ana@example.com\n\
             ATTENDEE;PARTSTAT=ACCEPTED;CN=priya.shah@example.com:mailto:priya.shah@example.com\n\
             ATTENDEE;PARTSTAT=DECLINED;CN=Tom Reed:mailto:tom@example.com\n\
             ATTENDEE;CUTYPE=RESOURCE;CN=Big Room:mailto:room@example.com\nEND:VEVENT\n"
        );
        let event = &candidates(&events)[0];
        assert_eq!(event.attendees, ["Ana Ruiz", "Priya Shah"]);
        assert!(!event.all_day);
        let all_day = format!("BEGIN:VEVENT\nDTSTART;VALUE=DATE:20260710\nSUMMARY:x\n{LINK}END:VEVENT\n");
        assert!(candidates(&all_day)[0].all_day);
    }
}
