//! Google Meet in a Chromium browser.
//!
//! Meet names nobody as talking in words: the tile of whoever is talking gets a
//! CSS class, a build name Google changes now and then (hence the config list).
//! A tile is the element seven levels above a name, holding only that name.

use super::{App, AxNode, Reading, name_like};
use std::ptr;

/// Levels from a name's text up to its tile, as measured by Yogurt.
const TILE_LEVELS: usize = 7;

/// Meet's own words that stand alone the way names do.
const NOT_NAMES: [&str; 32] = [
    "meet",
    "reframe",
    "captions",
    "chat",
    "people",
    "activities",
    "host controls",
    "present",
    "raise hand",
    "reactions",
    "recaptcha",
    "upgrade",
    "in the meeting",
    "contributors",
    "waiting to join",
    "raised hands",
    "hands raised",
    "viewers",
    "meeting host",
    "host",
    "co-host",
    "admit",
    "deny",
    "mute",
    "unmute",
    "muted",
    "unpin",
    "remove",
    "am",
    "pm",
    "presentation",
    "more",
];

/// Lowercase words that occur inside names, such as "Ana de la Cruz".
const PARTICLES: [&str; 27] = [
    "de", "del", "della", "der", "den", "di", "da", "das", "do", "dos", "du", "la", "le", "van", "von", "ter", "ten",
    "y", "e", "bin", "binti", "al", "el", "ibn", "zu", "of", "and",
];

/// Class Google puts on text people typed, so page translation leaves it alone.
const NAME_MARK: &str = "notranslate";

/// Finds the Meet call among `windows`; `None` if no window shows Meet.
pub fn read(windows: &[AxNode], speaking_classes: &[String]) -> Option<Reading> {
    let mut reading = Reading::new(App::Meet);
    let mut found = false;
    for window in windows {
        window.walk(&mut |page, _| {
            let Some(code) = page.url.as_deref().and_then(meeting_code) else {
                return;
            };
            // the main window, and a pop-out of the same call
            found = true;
            reading.key.get_or_insert_with(|| code.to_owned());
            read_page(page, speaking_classes, &mut reading);
        });
    }
    found.then_some(reading)
}

/// The code in a meeting's address: `https://meet.google.com/abc-defg-hij?…`.
fn meeting_code(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://meet.google.com/")?;
    let code = path.split(['?', '#', '/']).next()?;
    is_code(code).then_some(code)
}

/// Whether text has the form `abc-defg-hij`.
fn is_code(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.iter().map(|p| p.len()).eq([3, 4, 3]) && parts.concat().chars().all(|c| c.is_ascii_lowercase())
}

/// Adds everything one Meet page shows to `reading`.
fn read_page<'a>(page: &'a AxNode, speaking_classes: &[String], reading: &mut Reading) {
    // where the page marks typed text at all, only that can be a name
    let marked = page.any(&|n| n.has_class(NAME_MARK));
    // tiles with the names in them: (tile, name, is the user)
    let mut tiles: Vec<(&'a AxNode, Vec<(String, bool)>)> = Vec::new();
    page.walk(&mut |node, up| {
        if node.role == "AXButton" {
            let label = node.label().to_lowercase();
            reading.in_call |= label.starts_with("leave call");
            if label.starts_with("turn off microphone") {
                reading.muted = Some(false);
            } else if label.starts_with("turn on microphone") {
                reading.muted = Some(true);
            }
        }
        if up.len() < TILE_LEVELS || up.iter().any(|n| is_notice(n)) || up[1..].iter().any(|n| is_chat(n)) {
            return;
        }
        let path = &up[up.len() - TILE_LEVELS..];
        if path.iter().any(|n| is_control(n)) || (marked && !path.iter().any(|n| n.has_class(NAME_MARK))) {
            return;
        }
        let Some((name, me)) = node.text().and_then(parse_name) else {
            return;
        };
        match tiles.iter_mut().find(|(tile, _)| ptr::eq(*tile, path[0])) {
            Some((_, names)) => names.push((name, me)),
            None => tiles.push((path[0], vec![(name, me)])),
        }
    });
    for (tile, names) in tiles {
        let (name, _) = &names[0];
        if names.iter().any(|(other, _)| other != name) {
            continue; // a container of several people, not a tile
        }
        let speaking = tile.any(&|n| speaking_classes.iter().any(|class| n.has_class(class)));
        reading.add(name, speaking);
        if name == "You" || names.iter().any(|(_, me)| *me) {
            reading.me = Some(name.clone());
        }
    }
}

/// A toast, banner or other live area, whose text is a message.
fn is_notice(node: &AxNode) -> bool {
    node.subrole.as_deref().is_some_and(|s| {
        matches!(
            s,
            "AXApplicationAlert" | "AXApplicationStatus" | "AXApplicationLog" | "AXApplicationTimer"
        )
    })
}

/// The chat panel, where a one-word message looks like a name.
fn is_chat(node: &AxNode) -> bool {
    let label = node.label().to_lowercase();
    label
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| matches!(w, "chat" | "message" | "messages"))
}

/// A control, whose text is its label.
fn is_control(node: &AxNode) -> bool {
    matches!(
        node.role.as_str(),
        "AXButton"
            | "AXLink"
            | "AXMenuItem"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXMenuButton"
            | "AXTab"
    )
}

/// The name in a tile's text and whether it says it's the user, or `None` for
/// anything else Meet writes in a box of its own, such as toasts and tab titles.
fn parse_name(text: &str) -> Option<(String, bool)> {
    let text = text.trim();
    // a bracket after a name is a status: "(You)", "(Presenting)"
    let (name, status) = match text.strip_suffix(')').and_then(|t| t.rsplit_once('(')) {
        Some((name, status)) => (name.trim(), status),
        None => (text, ""),
    };
    let words: Vec<&str> = name.split_whitespace().collect();
    let lowercase = |w: &&str| w.chars().next().is_some_and(char::is_lowercase) && !PARTICLES.contains(w);
    let sentence = name.ends_with('.') && words.last().is_some_and(|w| w.chars().count() > 3);
    let is_name = name_like(name)
        && !is_code(name)
        && !NOT_NAMES.contains(&name.to_lowercase().as_str())
        && words.len() <= 5
        && (words.len() < 2 || !words.iter().any(lowercase))
        && !words.iter().any(|w| matches!(*w, "-" | "–" | "—"))
        && !sentence;
    is_name.then(|| (name.to_owned(), status.eq_ignore_ascii_case("you")))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{node, text};
    use super::*;

    fn classes() -> Vec<String> {
        vec!["v5h6Xc".to_owned()]
    }

    /// A tile: seven levels above the name, optionally with the speaking class.
    fn tile(name: &str, speaking: bool) -> AxNode {
        let tile = text(name).nested(TILE_LEVELS);
        if speaking { tile.class("v5h6Xc") } else { tile }
    }

    fn window(children: Vec<AxNode>) -> Vec<AxNode> {
        let page = node("AXWebArea", "", children).url("https://meet.google.com/abc-defg-hij?authuser=0");
        vec![node("AXWindow", "", vec![page.nested(3)])]
    }

    #[test]
    fn a_call() {
        let reading = read(
            &window(vec![
                node("AXButton", "Leave call", vec![]),
                node("AXButton", "Turn off microphone (⌘ + d)", vec![]),
                tile("Ana Ruiz", false),
                tile("Tom Reed", true),
                tile("Priya Shah (You)", false),
                tile("Reactions", false),
                tile("Your camera is on.", false),
                tile("10:42 AM", false),
            ]),
            &classes(),
        )
        .unwrap();
        assert!(reading.in_call);
        assert_eq!(reading.key.as_deref(), Some("abc-defg-hij"));
        assert_eq!(reading.participants, ["Ana Ruiz", "Tom Reed", "Priya Shah"]);
        assert_eq!(reading.speaking, ["Tom Reed"]);
        assert_eq!(reading.me.as_deref(), Some("Priya Shah"));
        assert_eq!(reading.muted, Some(false));
    }

    /// The lobby shows Meet but no leave button, and other pages aren't Meet.
    #[test]
    fn not_in_a_call() {
        let lobby = read(&window(vec![node("AXButton", "Join now", vec![])]), &classes()).unwrap();
        assert!(!lobby.in_call);
        let home = node("AXWebArea", "", vec![]).url("https://meet.google.com/landing");
        assert!(read(&[home], &classes()).is_none());
    }

    /// Chat messages, toasts and button labels are never people.
    #[test]
    fn ignores_other_text() {
        let toast = AxNode {
            subrole: Some("AXApplicationAlert".to_owned()),
            ..node("AXGroup", "", vec![tile("Someone Joined", false)])
        };
        let reading = read(
            &window(vec![
                node("AXGroup", "Chat with everyone", vec![tile("Lunch", false)]),
                toast,
                node("AXButton", "", vec![text("Reframe Now")]).nested(6),
            ]),
            &classes(),
        )
        .unwrap();
        assert!(reading.participants.is_empty(), "{:?}", reading.participants);
    }

    /// Where the page marks typed text, unmarked text is Meet's own.
    #[test]
    fn name_mark() {
        let named = text("Ana Ruiz").nested(1).class(NAME_MARK).nested(TILE_LEVELS - 1);
        let reading = read(&window(vec![named, tile("Developing Story", false)]), &classes()).unwrap();
        assert_eq!(reading.participants, ["Ana Ruiz"]);
    }

    #[test]
    fn names() {
        let name = |t| parse_name(t).map(|(name, _)| name);
        assert_eq!(name("Ana de la Cruz").as_deref(), Some("Ana de la Cruz"));
        assert_eq!(name("Sam Hill Jr.").as_deref(), Some("Sam Hill Jr."));
        assert_eq!(name("Reducing noise"), None);
        assert_eq!(name("Plan - Google Docs"), None);
        assert_eq!(name("abc-defg-hij"), None);
    }
}
