//! The Markdown file written for each call: details as YAML frontmatter, then
//! the summary and the transcript.

use chrono::{DateTime, Local, SecondsFormat};
use std::fmt::Write;
use std::path::PathBuf;

use crate::sessions::Meta;
use crate::speakers::same_name;
use crate::summary::Summary;
use crate::transcript::{Line, Transcript, join_lines};

/// Name of the speech model, for the frontmatter.
const TRANSCRIPTION_MODEL: &str = "cohere-transcribe-2.0-nano";

/// A call's title: the calendar's, or for an unscheduled call the app and who
/// was there, such as "Slack huddle with Ana Ruiz".
pub fn title(meta: &Meta, transcript: &Transcript) -> String {
    if let Some(title) = &meta.title {
        return title.clone();
    }
    let app = &meta.app_name;
    match transcript.participants.as_slice() {
        [] => app.clone(),
        [one] => format!("{app} with {one}"),
        [one, two] => format!("{app} with {one} and {two}"),
        [one, two, rest @ ..] => format!("{app} with {one}, {two} and {} more", rest.len()),
    }
}

/// Where the file goes in the repo: `2026-12/2026-12-22-1000-weekly-sync.md`.
pub fn path(meta: &Meta, title: &str) -> PathBuf {
    let start: DateTime<Local> = meta.start.with_timezone(&Local);
    let slug = slug(title);
    PathBuf::from(start.format("%Y-%m").to_string()).join(format!("{}-{slug}.md", start.format("%Y-%m-%d-%H%M")))
}

/// Lowercase words joined with hyphens, at most about 60 characters.
fn slug(title: &str) -> String {
    let mut slug = String::new();
    for word in title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        if slug.chars().count() + word.chars().count() > 60 {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word.to_lowercase());
    }
    if slug.is_empty() { "call".to_owned() } else { slug }
}

/// The whole file. `summary` and the model that wrote it are missing if Gemini
/// isn't set up or hasn't answered yet.
pub fn render(meta: &Meta, transcript: &Transcript, summary: Option<(&Summary, &str)>) -> String {
    let names = summary.map(|(s, _)| &s.names);
    let named = |line: &Line| match names.and_then(|names| names.get(&line.speaker)) {
        Some(name) => name.clone(),
        None => line.speaker.clone(),
    };
    let lines = transcript.lines.iter().map(|line| Line {
        speaker: named(line),
        ..line.clone()
    });
    // naming two voices the same can make neighbours of one person's lines
    let lines = join_lines(lines.collect());
    let mut speakers: Vec<&str> = Vec::new();
    for line in &lines {
        if !speakers.iter().any(|s| same_name(s, &line.speaker)) {
            speakers.push(&line.speaker);
        }
    }

    let time = |t: DateTime<chrono::Utc>| t.with_timezone(&Local).to_rfc3339_opts(SecondsFormat::Secs, false);
    let list = |items: &mut dyn Iterator<Item = &str>| format!("[{}]", items.map(yaml).collect::<Vec<_>>().join(", "));
    let mut out = String::from("---\n");
    let mut field = |key: &str, value: &str| {
        let _ = writeln!(out, "{key}: {value}");
    };
    field("title", &yaml(&title(meta, transcript)));
    field("start", &time(meta.start));
    field("end", &time(meta.end.unwrap_or(meta.start)));
    field("app", &yaml(&meta.app_name));
    if !meta.attendees.is_empty() {
        field("attendees", &list(&mut meta.attendees.iter().map(String::as_str)));
    }
    field("speakers", &list(&mut speakers.iter().copied()));
    if let Some(names) = names.filter(|names| !names.is_empty()) {
        field("inferred_speakers", "");
        for (label, name) in names {
            field(&format!("  {label}"), &yaml(name));
        }
    }
    field("transcription_model", TRANSCRIPTION_MODEL);
    if let Some((_, model)) = summary {
        field("summary_model", &yaml(model));
    }
    // a key with nothing after it is written without a trailing space
    let mut out = out.replace("inferred_speakers: \n", "inferred_speakers:\n");
    out.push_str("---\n\n");

    if let Some((summary, _)) = summary {
        let _ = write!(out, "## Summary\n\n{}\n\n", summary.summary);
        for topic in &summary.topics {
            let _ = write!(out, "### {}\n\n", topic.title);
            for point in &topic.points {
                let _ = writeln!(out, "- {point}");
            }
            out.push('\n');
        }
        let actions = summary.action_items.iter().map(|item| {
            let owner = item
                .owner
                .as_ref()
                .map_or_else(String::new, |o| format!("**{}:** ", rename(o, summary)));
            let due = item.due.as_ref().map_or_else(String::new, |due| format!(" ({due})"));
            format!("[ ] {owner}{}{due}", item.task)
        });
        section(&mut out, "Decisions", summary.decisions.iter().cloned());
        section(&mut out, "Action items", actions);
        section(&mut out, "Open questions", summary.open_questions.iter().cloned());
        // before the transcript is added, whose words must stay as they were said
        out = rename_labels(out, summary);
    }
    out.push_str("## Transcript\n");
    if lines.is_empty() {
        out.push_str("\nNo speech was found in the recording.\n");
    }
    for line in &lines {
        let _ = write!(out, "\n**{}** ({}): {}\n", line.speaker, clock(line.start), line.text);
    }
    out
}

/// The name accepted for a voice's label, or the text unchanged.
fn rename(speaker: &str, summary: &Summary) -> String {
    summary
        .names
        .get(speaker)
        .cloned()
        .unwrap_or_else(|| speaker.to_owned())
}

/// Replaces voices' labels in the notes Gemini wrote, which came before we had
/// accepted its names. The frontmatter keeps them, to show which were inferred.
fn rename_labels(text: String, summary: &Summary) -> String {
    let Some((front, body)) = text.split_once("---\n\n") else {
        return text;
    };
    let mut body = body.to_owned();
    for (label, name) in &summary.names {
        body = replace_label(&body, label, name);
    }
    format!("{front}---\n\n{body}")
}

/// Replaces `label` with `name`, except where a digit follows: "Unknown 1" is
/// not the start of "Unknown 12", which is another voice.
fn replace_label(text: &str, label: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(label) {
        let after = &rest[at + label.len()..];
        out.push_str(&rest[..at]);
        out.push_str(if after.starts_with(|c: char| c.is_ascii_digit()) {
            label
        } else {
            name
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// A heading and a list; nothing at all if the list is empty.
fn section(out: &mut String, heading: &str, items: impl Iterator<Item = String>) {
    let mut items = items.peekable();
    if items.peek().is_some() {
        let _ = write!(out, "## {heading}\n\n");
        for item in items {
            let _ = writeln!(out, "- {}", item.trim());
        }
        out.push('\n');
    }
}

/// Seconds as "02:07", or "1:02:07" from an hour.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a time within a call"
)]
fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match hours {
        0 => format!("{minutes:02}:{seconds:02}"),
        _ => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

/// Text as a YAML value, quoted unless plainly safe. A JSON string is valid YAML.
fn yaml(text: &str) -> String {
    let first = text.chars().next().is_some_and(char::is_alphabetic);
    let safe = text.chars().all(|c| c.is_alphanumeric() || " .-_()/&'".contains(c));
    let word = matches!(
        text.to_lowercase().as_str(),
        "yes" | "no" | "on" | "off" | "true" | "false" | "null" | "y" | "n"
    );
    if first && safe && !word && text.trim() == text {
        text.to_owned()
    } else {
        serde_json::Value::from(text).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::{ActionItem, Topic};
    use chrono::{TimeDelta, TimeZone};
    use std::collections::BTreeMap;

    fn meta() -> Meta {
        let start = Local.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap().to_utc();
        Meta {
            title: Some("Weekly sync: Q1".to_owned()),
            attendees: vec!["Priya Shah".to_owned(), "Tom Reed".to_owned()],
            end: Some(start + TimeDelta::minutes(42)),
            ..Meta::new(start, "us.zoom.xos", "Zoom")
        }
    }

    fn transcript() -> Transcript {
        let line = |start: f64, speaker: &str, text: &str| Line {
            start,
            end: start + 5.0,
            speaker: speaker.to_owned(),
            text: text.to_owned(),
        };
        Transcript {
            lines: vec![
                line(12.0, "Priya Shah", "Shall we start with the launch date?"),
                line(18.0, "Unknown 1", "It still works."),
                line(24.0, "Unknown 2", "For me too."),
                line(3700.0, "Priya Shah", "Thanks, Tom."),
            ],
            participants: vec!["Tom Reed".to_owned()],
        }
    }

    #[test]
    fn with_summary() {
        let summary = Summary {
            names: BTreeMap::from([("Unknown 1".to_owned(), "Tom Reed".to_owned())]),
            summary: "Unknown 1 confirmed the launch date.".to_owned(),
            decisions: vec!["Launch on the 5th".to_owned()],
            action_items: vec![ActionItem {
                task: "Tell the team".to_owned(),
                owner: Some("Unknown 1".to_owned()),
                due: Some("Friday".to_owned()),
            }],
            open_questions: vec![],
            ..Summary::default()
        };
        let text = render(&meta(), &transcript(), Some((&summary, "gemini-4-argon")));
        let (_, rest) = text.split_once("app: ").unwrap();
        assert!(text.starts_with("---\ntitle: \"Weekly sync: Q1\"\nstart: 2026-12-22T10:00:00"));
        assert_eq!(
            rest,
            "Zoom\nattendees: [Priya Shah, Tom Reed]\nspeakers: [Priya Shah, Tom Reed, Unknown 2]\n\
             inferred_speakers:\n  Unknown 1: Tom Reed\ntranscription_model: cohere-transcribe-2.0-nano\n\
             summary_model: gemini-4-argon\n---\n\n## Summary\n\nTom Reed confirmed the launch date.\n\n\
             ## Decisions\n\n- Launch on the 5th\n\n## Action items\n\n- [ ] **Tom Reed:** Tell the team (Friday)\n\n\
             ## Transcript\n\n**Priya Shah** (00:12): Shall we start with the launch date?\n\n\
             **Tom Reed** (00:18): It still works.\n\n**Unknown 2** (00:24): For me too.\n\n\
             **Priya Shah** (1:01:40): Thanks, Tom.\n"
        );
    }

    /// Topics are sections under the summary, with voices renamed in them too.
    #[test]
    fn topics_are_sections() {
        let summary = Summary {
            names: BTreeMap::from([("Unknown 1".to_owned(), "Tom Reed".to_owned())]),
            summary: "A sync.".to_owned(),
            topics: vec![Topic {
                title: "Launch date".to_owned(),
                points: vec!["Unknown 1 confirmed the 5th.".to_owned(), "Budget is 40k.".to_owned()],
            }],
            decisions: vec!["Launch on the 5th".to_owned()],
            ..Summary::default()
        };
        let text = render(&meta(), &transcript(), Some((&summary, "gemini-4-argon")));
        let expected = "## Summary\n\nA sync.\n\n### Launch date\n\n- Tom Reed confirmed the 5th.\n- Budget is 40k.\n\n## Decisions";
        assert!(text.contains(expected), "{text}");
    }

    /// Only whole labels are renamed, and only in what Gemini wrote.
    #[test]
    fn labels_are_renamed_whole() {
        let mut transcript = transcript();
        transcript.lines[0].text = "Is that Unknown 1 again?".to_owned();
        transcript.lines[2].speaker = "Unknown 10".to_owned();
        let summary = Summary {
            names: BTreeMap::from([("Unknown 1".to_owned(), "Tom Reed".to_owned())]),
            summary: "Unknown 10 asked and Unknown 1 answered.".to_owned(),
            ..Summary::default()
        };
        let text = render(&meta(), &transcript, Some((&summary, "gemini-4-argon")));
        assert!(text.contains("Unknown 10 asked and Tom Reed answered."), "{text}");
        assert!(
            text.contains("**Priya Shah** (00:12): Is that Unknown 1 again?"),
            "{text}"
        );
        assert!(text.contains("**Unknown 10** (00:24)"), "{text}");
    }

    #[test]
    fn without_summary() {
        let text = render(&meta(), &transcript(), None);
        assert!(!text.contains("## Summary") && !text.contains("summary_model"));
        assert!(text.contains("**Unknown 1** (00:18)"));
    }

    #[test]
    fn titles_and_paths() {
        assert_eq!(
            path(&meta(), "Weekly sync: Q1 / Ana").to_str(),
            Some("2026-12/2026-12-22-1000-weekly-sync-q1-ana.md")
        );
        assert_eq!(slug("🎉"), "call");
        assert!(slug(&"word ".repeat(40)).len() <= 60);
        let adhoc = Meta { title: None, ..meta() };
        let mut transcript = transcript();
        assert_eq!(title(&adhoc, &transcript), "Zoom with Tom Reed");
        transcript.participants = ["Ana", "Tom", "Lee", "Sam"].map(str::to_owned).into();
        assert_eq!(title(&adhoc, &transcript), "Zoom with Ana, Tom and 2 more");
    }

    #[test]
    fn yaml_quoting() {
        assert_eq!(yaml("Ana Ruiz"), "Ana Ruiz");
        assert_eq!(yaml("a: b"), "\"a: b\"");
        assert_eq!(yaml("No"), "\"No\"");
        assert_eq!(yaml("[x] \"y\""), r#""[x] \"y\"""#);
    }
}
