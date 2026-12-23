//! Matches the voices separated from a call's audio to the names its window
//! showed, by comparing when each was talking over the whole call.

use std::collections::{BTreeMap, BTreeSet};

use super::Reading;

/// How long a reading stands for if no newer one follows, in seconds, so a
/// stuck app can't keep naming someone.
const READING_EXPIRES: f64 = 2.0;
/// Least time a name and voice must have coincided, in seconds.
const MIN_EVIDENCE: f64 = 2.0;
/// Share of a voice's evidence the best name needs.
const CLEAR_WINNER: f64 = 0.6;
/// Fewest readings needed to conclude that a call only had two people.
const MIN_READINGS: usize = 10;

/// Every reading of a call's window, in order of time.
#[derive(Default)]
pub struct Timeline {
    /// Seconds since the recording started, and what was shown, if readable.
    readings: Vec<(f64, Option<Reading>)>,
    my_name: Option<String>,
}

impl Timeline {
    /// `my_name` is from the config, for apps that don't say who the user is.
    pub fn new(readings: Vec<(f64, Option<Reading>)>, my_name: Option<String>) -> Self {
        Self { readings, my_name }
    }

    /// Each successful reading with the time it covers.
    fn spans(&self) -> impl Iterator<Item = (f64, f64, &Reading)> {
        self.readings.iter().enumerate().filter_map(|(i, (start, reading))| {
            let next = self.readings.get(i + 1).map_or(f64::INFINITY, |(t, _)| *t);
            Some((*start, next.min(start + READING_EXPIRES), reading.as_ref()?))
        })
    }

    /// Names the app used for the user at any point, and the configured one.
    fn my_names(&self) -> BTreeSet<String> {
        let shown = self.spans().filter_map(|(.., r)| r.me.as_deref());
        shown.chain(self.my_name.as_deref()).map(normalise).collect()
    }

    /// Everyone else the window ever showed, in order of appearance.
    pub fn others(&self) -> Vec<String> {
        let mut seen = self.my_names();
        // Meet's name for the user before it shows the real one
        seen.insert("you".to_owned());
        let all = self.spans().flat_map(|(.., r)| &r.participants);
        all.filter(|name| seen.insert(normalise(name))).cloned().collect()
    }

    /// Times the user was muted in the app, as (start, end) in seconds. Each
    /// ends at its last muted reading, not at the reading after it: the user
    /// unmuted somewhere between the two and may have spoken at once.
    pub fn muted(&self) -> Vec<(f64, f64)> {
        // start, time of the last muted reading, and when that reading runs out
        let mut spans: Vec<(f64, f64, f64)> = Vec::new();
        for (start, end, _) in self.spans().filter(|(.., r)| r.muted == Some(true)) {
            match spans.last_mut() {
                Some(last) if start <= last.2 => (last.1, last.2) = (start, end),
                _ => spans.push((start, start, end)),
            }
        }
        let spans = spans.into_iter().filter(|(start, last, _)| start < last);
        spans.map(|(start, last, _)| (start, last)).collect()
    }

    /// When the window showed that the user had left for good, in seconds. `None`
    /// if it only stopped being readable, as the call may have gone on.
    pub fn left(&self) -> Option<f64> {
        let last = self
            .readings
            .iter()
            .rposition(|(_, r)| r.as_ref().is_some_and(|r| r.in_call))?;
        let (time, reading) = self.readings.get(last + 1)?;
        reading.is_some().then_some(*time)
    }

    /// Names for voices, given each voice's turns as (voice, start, end). Voices
    /// without a clear match are left out.
    pub fn name_voices<'a>(&self, turns: &[(&'a str, f64, f64)]) -> BTreeMap<&'a str, String> {
        let others = self.others();
        // with one other person in the call, the other side can only be them
        if let [only] = others.as_slice()
            && self.spans().count() >= MIN_READINGS
        {
            return turns.iter().map(|(voice, ..)| (*voice, only.clone())).collect();
        }

        let mine = self.my_names();
        let steady = self.steady_marks();
        let mut evidence: BTreeMap<&str, BTreeMap<String, f64>> = BTreeMap::new();
        for (start, end, reading) in self.spans() {
            let mut talking = reading
                .speaking
                .iter()
                .map(|n| normalise(n))
                .filter(|n| !mine.contains(n) && !steady.contains(n));
            // several people marked at once say nothing about whose voice it is
            let (Some(name), None) = (talking.next(), talking.next()) else {
                continue;
            };
            for (voice, turn_start, turn_end) in turns {
                let overlap = end.min(*turn_end) - start.max(*turn_start);
                if overlap > 0.0 {
                    *evidence.entry(voice).or_default().entry(name.clone()).or_default() += overlap;
                }
            }
        }
        evidence
            .into_iter()
            .filter_map(|(voice, names)| {
                let total: f64 = names.values().sum();
                let (best, time) = names.into_iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
                if time < MIN_EVIDENCE || time < CLEAR_WINNER * total {
                    return None;
                }
                let name = others.iter().find(|name| normalise(name) == best)?;
                Some((voice, name.clone()))
            })
            .collect()
    }

    /// People marked as talking nearly all the time while others come and go: a
    /// pinned or presenting tile, not speech. (Someone marked alone all along is
    /// giving a talk.)
    fn steady_marks(&self) -> BTreeSet<String> {
        let mut total = 0;
        let mut crowded = 0;
        let mut marked: BTreeMap<String, usize> = BTreeMap::new();
        for (.., reading) in self.spans() {
            total += 1;
            crowded += usize::from(reading.speaking.len() >= 2);
            for name in &reading.speaking {
                *marked.entry(normalise(name)).or_default() += 1;
            }
        }
        if crowded * 2 < total {
            return BTreeSet::new();
        }
        marked
            .into_iter()
            .filter(|(_, n)| n * 5 >= total * 4)
            .map(|(name, _)| name)
            .collect()
    }
}

/// A name reduced for comparison: lowercase, single spaces, and "Ruiz, Ana" as
/// "ana ruiz", because calendars and call apps differ in the order.
fn normalise(name: &str) -> String {
    let lower = name.to_lowercase();
    let reordered = match lower.split_once(',') {
        Some((family, given)) if !given.contains(',') => format!("{given} {family}"),
        _ => lower,
    };
    reordered.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether two spellings are the same person's name.
pub fn same_name(a: &str, b: &str) -> bool {
    normalise(a) == normalise(b)
}

/// Everyone in a calendar's list of names except the user, or `None` if it isn't
/// clear which one is the user. Calendars often only know a first name, so "Ana"
/// counts as "Ana Ruiz" if nobody else in the list fits.
pub fn without_me<'a>(names: &'a [String], my_name: &str) -> Option<Vec<&'a String>> {
    let mine = normalise(my_name);
    let my_words: BTreeSet<&str> = mine.split(' ').collect();
    let partly_me = |name: &String| {
        let name = normalise(name);
        let words: BTreeSet<&str> = name.split(' ').collect();
        words.is_subset(&my_words) || my_words.is_subset(&words)
    };
    let me = names.iter().position(|name| same_name(name, my_name)).or_else(|| {
        let mut matches = (0..names.len()).filter(|i| partly_me(&names[*i]));
        matches.next().filter(|_| matches.next().is_none())
    })?;
    Some(
        names
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != me)
            .map(|(_, name)| name)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::App;
    use super::*;

    /// A reading every 0.25 s from the names `speaking` gives for each time.
    fn timeline(seconds: u32, participants: &[&str], speaking: impl Fn(f64) -> Vec<&'static str>) -> Timeline {
        let reading = |t: f64| Reading {
            in_call: true,
            me: Some("Priya Shah".to_owned()),
            participants: participants.iter().map(|&n| n.to_owned()).collect(),
            speaking: speaking(t).into_iter().map(str::to_owned).collect(),
            ..Reading::new(App::Meet)
        };
        let times = (0..seconds * 4).map(|i| f64::from(i) / 4.0);
        Timeline::new(times.map(|t| (t, Some(reading(t)))).collect(), None)
    }

    const PEOPLE: [&str; 3] = ["Priya Shah", "Ana Ruiz", "Tom Reed"];

    /// Marks lag speech by a second, and voices still get the right names.
    #[test]
    fn majority_despite_lag() {
        let ana_first = |t: f64| {
            vec![if (t - 1.0).rem_euclid(20.0) < 10.0 {
                "Ana Ruiz"
            } else {
                "Tom Reed"
            }]
        };
        let turns = [
            ("a", 0.0, 10.0),
            ("b", 10.0, 20.0),
            ("a", 20.0, 30.0),
            ("c", 30.0, 31.0),
        ];
        let names = timeline(40, &PEOPLE, ana_first).name_voices(&turns);
        assert_eq!(names["a"], "Ana Ruiz");
        assert_eq!(names["b"], "Tom Reed");
        // one second isn't enough to name a voice
        assert!(!names.contains_key("c"));
    }

    #[test]
    fn no_clear_winner() {
        let alternating = |t: f64| {
            vec![if t.rem_euclid(2.0) < 1.0 {
                "Ana Ruiz"
            } else {
                "Tom Reed"
            }]
        };
        assert!(
            timeline(20, &PEOPLE, alternating)
                .name_voices(&[("a", 0.0, 20.0)])
                .is_empty()
        );
        // the user's own mark never names someone else's voice
        let me = |_| vec!["Priya Shah"];
        assert!(timeline(20, &PEOPLE, me).name_voices(&[("a", 0.0, 20.0)]).is_empty());
    }

    #[test]
    fn one_other_person() {
        let names = timeline(20, &PEOPLE[..2], |_| vec![]).name_voices(&[("a", 0.0, 1.0), ("b", 5.0, 6.0)]);
        assert_eq!(names["a"], "Ana Ruiz");
        assert_eq!(names["b"], "Ana Ruiz");
    }

    /// A tile that is always marked is ignored, so the other mark counts.
    #[test]
    fn steady_mark() {
        let people = ["Priya Shah", "Ana Ruiz", "Tom Reed", "Lee Wong"];
        let speaking = |t: f64| vec!["Lee Wong", if t < 10.0 { "Ana Ruiz" } else { "Tom Reed" }];
        let names = timeline(20, &people, speaking).name_voices(&[("a", 0.0, 10.0), ("b", 10.0, 20.0)]);
        assert_eq!(names["a"], "Ana Ruiz");
        assert_eq!(names["b"], "Tom Reed");
    }

    /// A stuck window stops counting after two seconds.
    #[test]
    fn stale_readings_expire() {
        let mut stuck = timeline(1, &PEOPLE, |_| vec!["Ana Ruiz"]);
        assert!((stuck.spans().last().unwrap().1 - 2.75).abs() < 1e-9);
        for (_, reading) in &mut stuck.readings {
            reading.as_mut().unwrap().muted = Some(true);
        }
        // muted is only certain up to the last reading that showed it
        assert_eq!(stuck.muted(), [(0.0, 0.75)]);
        // unmuted at 0.5 s: what was said from 0.25 s on is kept
        stuck.readings[2].1.as_mut().unwrap().muted = Some(false);
        stuck.readings[3].1.as_mut().unwrap().muted = Some(false);
        assert_eq!(stuck.muted(), [(0.0, 0.25)]);
    }

    #[test]
    fn leaving() {
        let mut call = timeline(2, &PEOPLE, |_| vec![]);
        assert_eq!(call.left(), None);
        call.readings.push((2.0, None));
        assert_eq!(call.left(), None);
        // back again, then the page says the call is over
        call.readings.extend(timeline(1, &PEOPLE, |_| vec![]).readings);
        call.readings.push((3.0, Some(Reading::new(App::Meet))));
        call.readings.push((3.25, None));
        assert_eq!(call.left(), Some(3.0));
    }

    #[test]
    fn finding_me() {
        let others = |names: &[&str], me: &str| {
            let names: Vec<String> = names.iter().map(|&n| n.to_owned()).collect();
            without_me(&names, me).map(|others| others.into_iter().cloned().collect::<Vec<_>>())
        };
        assert_eq!(others(&["Tom", "Ana"], "Ana Ruiz").unwrap(), ["Tom"]);
        assert_eq!(others(&["Tom", "Ana Ruiz"], "Ana").unwrap(), ["Tom"]);
        // the full name wins over a first name
        assert_eq!(others(&["Ana", "Ana Ruiz"], "Ana Ruiz").unwrap(), ["Ana"]);
        // either could be the user, or neither
        assert_eq!(others(&["Ana Wong", "Ana Reed"], "Ana"), None);
        assert_eq!(others(&["Tom", "Ana Wong"], "Ana Ruiz"), None);
    }

    #[test]
    fn name_order() {
        assert!(same_name("Ruiz, Ana", "ana  Ruiz"));
        assert!(!same_name("Ana Ruiz", "Ana"));
    }
}
