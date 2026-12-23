//! Microsoft Teams, in a browser or the desktop app. Reads English labels only.
//!
//! Best effort: reports differ on whether the class used here follows speech.

use super::{App, AxNode, Reading, name_like, same_name};

/// Class of the last child of a tile while that person is talking.
const SPEAKING: &str = "vdi-frame-occlusion";
/// Start of the user's own tile's label.
const MYSELF: &str = "Myself video,";

/// Reads a Teams call; `None` if no window shows one.
pub fn read(windows: &[AxNode], my_name: Option<&str>) -> Option<Reading> {
    let mut reading = Reading::new(App::Teams);
    for window in windows {
        // the calendar and chat windows are Teams too, but can't hang up
        if !window.any(&|n| n.id.as_deref() == Some("hangup-button")) {
            continue;
        }
        reading.in_call = true;
        window.walk(&mut |node, up| {
            let label = node.label();
            if label.starts_with("Unmute mic") {
                reading.muted = Some(true);
            } else if label.starts_with("Mute mic") {
                reading.muted = Some(false);
            }
            let (name, me, speaking) = if let Some((name, me)) = tile_name(node) {
                let speaking = node.children.last().is_some_and(|child| child.has_class(SPEAKING));
                (name, me, speaking)
            } else if let Some(name) = roster_name(node, up) {
                (name, false, false)
            } else {
                return;
            };
            reading.add(name, speaking);
            if me || my_name.is_some_and(|my_name| same_name(my_name, name)) {
                reading.me = Some(name.to_owned());
            }
        });
    }
    reading.in_call.then_some(reading)
}

/// The person in a video tile: a menu item labelled "Ana Ruiz, Muted, Has context
/// menu", or for the user "Myself video, Ana Ruiz, …". Also says if it's the user.
fn tile_name(node: &AxNode) -> Option<(&str, bool)> {
    let label = node.label();
    let hint = label.ends_with("Has context menu") || label.ends_with("Context menu is available");
    if node.role != "AXMenuItem" || !hint {
        return None;
    }
    let (label, me) = match label.strip_prefix(MYSELF) {
        Some(rest) => (rest, true),
        None => (label, false),
    };
    // status such as "Bad network connection indicator" can come before the name
    let is_status = |field: &str| {
        let field = field.to_lowercase();
        field.contains("indicator") || field.contains("network") || field.contains("hand raised") || field == "pinned"
    };
    let name = label.split(',').map(str::trim).find(|field| !is_status(field))?;
    let (name, tagged) = match name.strip_suffix("(You)") {
        Some(name) => (name.trim(), true),
        None => (name, false),
    };
    name_like(name).then_some((name, me || tagged))
}

/// The person in a row of the People panel, by Teams' own element identifiers.
fn roster_name<'a>(node: &'a AxNode, up: &[&AxNode]) -> Option<&'a str> {
    let has_id = |n: &AxNode, prefix: &str| n.id.as_deref().is_some_and(|id| id.starts_with(prefix));
    let in_row = up.iter().any(|n| has_id(n, "calling-roster-item-"));
    (in_row && has_id(node, "roster-avatar-img-"))
        .then(|| node.label())
        .filter(|name| name_like(name))
}

#[cfg(test)]
mod tests {
    use super::super::testing::node;
    use super::*;

    #[test]
    fn a_call() {
        let window = node(
            "AXWindow",
            "",
            vec![
                node("AXButton", "Leave", vec![]).id("hangup-button"),
                node("AXButton", "Unmute mic (⌘⇧M)", vec![]),
                node(
                    "AXMenuItem",
                    "Tom Reed, Unmuted, Has context menu",
                    vec![node("AXGroup", "", vec![]), node("AXGroup", "", vec![]).class(SPEAKING)],
                ),
                node(
                    "AXMenuItem",
                    "Myself video, Bad network connection indicator, Priya Shah, Muted, Has context menu",
                    vec![],
                ),
                node("AXMenuItem", "Settings", vec![]),
                node(
                    "AXRow",
                    "",
                    vec![node("AXImage", "Ana Ruiz", vec![]).id("roster-avatar-img-1")],
                )
                .id("calling-roster-item-1"),
            ],
        );
        let reading = read(&[window], None).unwrap();
        assert_eq!(reading.participants, ["Tom Reed", "Priya Shah", "Ana Ruiz"]);
        assert_eq!(reading.speaking, ["Tom Reed"]);
        assert_eq!((reading.me.as_deref(), reading.muted), (Some("Priya Shah"), Some(true)));
    }

    /// The calendar lists people, but nobody is in a call.
    #[test]
    fn calendar_window() {
        let window = node(
            "AXWindow",
            "",
            vec![node("AXMenuItem", "Ana Ruiz, Has context menu", vec![])],
        );
        assert!(read(&[window], None).is_none());
    }
}
