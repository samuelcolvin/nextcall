//! Slack huddles in the desktop app. Reads English labels only.
//!
//! The huddle is a window of its own or part of the main one. Most tiles have an identifier that says whose it is, and the one of whoever is
//! talking gets a readable CSS class, about 1.5 s longer than they talk.

use super::{App, AxNode, Reading, name_like};

const TILE: &str = "huddle-grid-gridcell";
/// The only mark of a tile in some layouts, where it has no identifier.
const TILE_CLASS: &str = "p-huddle_peer_tile";
/// A hidden description inside a tile, whose identifier starts the same way.
const TILE_DESCRIPTION: &str = "a11y_huddle_peer_tile_description";
const SPEAKING: &str = "p-huddle_peer_tile__overlay--active_speaker";

/// Cuts a window down to the elements about a huddle, with what contains them.
/// False if there are none.
pub fn keep_huddle(node: &mut AxNode) -> bool {
    let words = [&node.id, &node.description, &node.title];
    let mentions = |text: &str| text.to_lowercase().contains("huddle");
    if words.into_iter().flatten().any(|t| mentions(t)) || node.classes.iter().any(|c| mentions(c)) {
        // messages can mention huddles too, but only a tile's contents matter
        if !node.id.as_deref().is_some_and(|id| id.starts_with(TILE)) {
            node.children.retain_mut(keep_huddle);
        }
        return true;
    }
    node.value = None;
    node.children.retain_mut(keep_huddle);
    !node.children.is_empty()
}

/// Reads a huddle; `None` if no window shows one the user has joined. Slack
/// sometimes hides its elements for a moment, so `None` doesn't mean it's over.
pub fn read(windows: &[AxNode]) -> Option<Reading> {
    let mut reading = Reading::new(App::Slack);
    for window in windows {
        window.walk(&mut |node, _| {
            // only there once joined, unlike the microphone, which Slack opens before
            reading.in_call |= node.role == "AXButton" && node.label().eq_ignore_ascii_case("leave huddle");
            let id = node.id.as_deref().unwrap_or_default();
            let tile = id.starts_with(TILE) || node.has_class(TILE_CLASS);
            if !tile || id.contains(TILE_DESCRIPTION) {
                return;
            }
            reading.in_call = true;
            let (mut name, mut muted) = (None, None);
            node.walk(&mut |part, _| {
                for label in [&part.description, &part.title, &part.value].into_iter().flatten() {
                    // Slack writes a curly apostrophe, and a straight one costs nothing to accept
                    name = name.or_else(|| {
                        let label = label.strip_prefix("View ")?;
                        label
                            .strip_suffix("'s profile")
                            .or_else(|| label.strip_suffix("’s profile"))
                    });
                    if label.contains("audio is on") {
                        muted = Some(false);
                    } else if label.contains("audio is off") {
                        muted = Some(true);
                    }
                }
            });
            let me = id.contains("-self_");
            if me {
                reading.muted = muted;
            }
            if let Some(name) = name.filter(|name| name_like(name)) {
                reading.add(name, node.any(&|n| n.has_class(SPEAKING)));
                if me {
                    reading.me = Some(name.to_owned());
                }
            }
        });
    }
    reading.in_call.then_some(reading)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{node, text};
    use super::*;
    use std::slice;

    fn tile(id: &str, name: &str, audio: &str, speaking: bool) -> AxNode {
        let overlay = node("AXGroup", "", vec![]);
        node(
            "AXGroup",
            "",
            vec![
                node("AXButton", &format!("View {name}'s profile"), vec![]),
                node("AXGroup", &format!("{name}, audio is {audio}"), vec![])
                    .id(&format!("{TILE}-x_{TILE_DESCRIPTION}")),
                if speaking { overlay.class(SPEAKING) } else { overlay },
            ],
        )
        .id(id)
    }

    #[test]
    fn a_huddle() {
        let window = node(
            "AXWindow",
            "",
            vec![
                tile("huddle-grid-gridcell-self_U0AAAAAAA", "Priya Shah", "off", false),
                tile("huddle-grid-gridcell-peer_U0BBBBBBB", "Tom Reed", "on", true),
            ],
        );
        let reading = read(&[window]).unwrap();
        assert!(reading.in_call);
        assert_eq!(reading.participants, ["Priya Shah", "Tom Reed"]);
        assert_eq!(reading.speaking, ["Tom Reed"]);
        assert_eq!((reading.me.as_deref(), reading.muted), (Some("Priya Shah"), Some(true)));
        assert!(read(&[node("AXWindow", "general - Slack", vec![])]).is_none());
    }

    /// A tile as Slack showed it in December 2026: the name is the cell's own
    /// label, with a curly apostrophe.
    fn real_tile(name: &str, speaking: bool) -> AxNode {
        let overlay = node("AXGroup", "video is on, audio is on", vec![]).class("p-huddle_peer_tile__name_overlay");
        let overlay = if speaking { overlay.class(SPEAKING) } else { overlay };
        node("AXCell", &format!("View {name}’s profile"), vec![overlay]).class(TILE_CLASS)
    }

    /// Both real layouts give names: with identifiers, and with only a class.
    #[test]
    fn real_layouts() {
        let with_ids = vec![
            real_tile("Priya Shah", false).id("huddle-grid-gridcell-self_U0AAAAAAA"),
            real_tile("Tom Reed", true).id("huddle-grid-gridcell-peer_U0BBBBBBB"),
        ];
        let reading = read(&[node("AXWindow", "", with_ids)]).unwrap();
        assert_eq!(reading.participants, ["Priya Shah", "Tom Reed"]);
        assert_eq!(reading.speaking, ["Tom Reed"]);
        assert_eq!(reading.me.as_deref(), Some("Priya Shah"));

        let description = node("AXGroup", "", vec![]).id(&format!("undefined-{TILE_DESCRIPTION}"));
        let without_ids = vec![real_tile("Priya Shah", false), real_tile("Tom Reed", true), description];
        let mut window = node("AXWindow", "", without_ids);
        assert!(keep_huddle(&mut window));
        let reading = read(&[window]).unwrap();
        assert_eq!(reading.participants, ["Priya Shah", "Tom Reed"]);
        assert_eq!(reading.speaking, ["Tom Reed"]);
    }

    /// Messages are dropped from a window with a huddle, and nothing the parser
    /// needs is.
    #[test]
    fn messages_are_not_kept() {
        let mut window = node(
            "AXWindow",
            "general - Slack",
            vec![
                node("AXGroup", "Messages", vec![text("Our secret plan")]),
                node("AXButton", "Leave huddle", vec![]).nested(3),
                tile("huddle-grid-gridcell-peer_U0BBBBBBB", "Tom Reed", "on", true).nested(5),
            ],
        );
        let before = read(slice::from_ref(&window));
        assert!(keep_huddle(&mut window));
        assert!(!format!("{window:?}").contains("secret"));
        assert_eq!(read(&[window]), before);
        assert_eq!(before.unwrap().speaking, ["Tom Reed"]);
        assert!(!keep_huddle(&mut node("AXWindow", "general - Slack", vec![text("hi")])));
    }
}
