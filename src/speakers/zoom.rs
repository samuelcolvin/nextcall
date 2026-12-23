//! Zoom's desktop app. Reads English labels only.
//!
//! Each video tile is described as "Name, Computer audio unmuted, Video on". Zoom
//! 7.2.5 stopped adding "Active speaker", so when nobody is marked we use what
//! it still gives away: the order of the tiles, their size, and who is muted.

use super::{App, AxNode, Reading, name_like, same_name};

/// One video tile.
struct Tile {
    name: String,
    me: bool,
    talking: bool,
    /// `None` for someone with no audio, or on a phone.
    muted: Option<bool>,
    area: i64,
}

/// Reads Zoom's meeting windows; `None` if there are none. `my_name` finds the
/// user's own tile, which nothing in the window marks.
pub fn read(windows: &[AxNode], my_name: Option<&str>) -> Option<Reading> {
    if windows.is_empty() {
        return None;
    }
    let mut reading = Reading::new(App::Zoom);
    reading.in_call = true;
    let mut tiles: Vec<Tile> = Vec::new();
    for window in windows {
        window.walk(&mut |node, up| {
            if node.role == "AXTabGroup" {
                tiles.extend(parse_tile(node));
            } else if node.role == "AXRow" && up.iter().any(|n| n.label().starts_with("Participants list")) {
                if let Some((name, me)) = participant_row(node) {
                    reading.add(&name, false);
                    if me {
                        reading.me = Some(name);
                    }
                }
            } else if let Some(name) = node.text().and_then(|t| t.strip_prefix("Talking:")) {
                // the small floating window
                let (name, _) = split_tags(name);
                if name_like(name) {
                    reading.add(name, true);
                }
            }
        });
    }
    for tile in &mut tiles {
        tile.me |= [my_name, reading.me.as_deref()]
            .into_iter()
            .flatten()
            .any(|me| same_name(me, &tile.name));
        if tile.me {
            reading.me = Some(tile.name.clone());
            reading.muted = tile.muted.or(reading.muted);
        }
        reading.add(&tile.name, tile.talking);
    }
    if reading.speaking.is_empty()
        && let Some(name) = infer_speaker(&tiles)
    {
        reading.add(&name, true);
    }
    Some(reading)
}

/// Who is probably talking when Zoom marks nobody.
fn infer_speaker(tiles: &[Tile]) -> Option<String> {
    let unmuted = |tile: &&Tile| tile.muted == Some(false);
    // Speaker View draws whoever is talking much bigger than everyone else
    let biggest = tiles.iter().max_by_key(|t| t.area)?;
    let next = tiles
        .iter()
        .filter(|t| !same_name(&t.name, &biggest.name))
        .map(|t| t.area)
        .max();
    if next.is_some_and(|next| next > 0 && biggest.area > 4 * next) {
        return Some(biggest).filter(unmuted).map(|t| t.name.clone());
    }
    // otherwise Zoom keeps the talking person's tile last
    if tiles.len() >= 3
        && let Some(last) = tiles.last().filter(unmuted)
    {
        return Some(last.name.clone());
    }
    // a muted person can't be heard, so one unmuted other person has to be it
    let others: Vec<&Tile> = tiles.iter().filter(|t| !t.me).collect();
    if others.len() == tiles.len() || others.len() < 2 || others.iter().any(|t| t.muted.is_none()) {
        return None;
    }
    let mut open = others.into_iter().filter(unmuted);
    match (open.next(), open.next()) {
        (Some(only), None) => Some(only.name.clone()),
        _ => None,
    }
}

/// Parses "Ana Ruiz (Host), Computer audio unmuted, Video off, Active speaker".
/// The name is everything before the audio state, as names can contain commas.
fn parse_tile(node: &AxNode) -> Option<Tile> {
    let label = node.label();
    let fields: Vec<&str> = label.split(',').map(str::trim).collect();
    let audio = |field: &str| match field.to_lowercase().as_str() {
        "computer audio unmuted" => Some(Some(false)),
        "computer audio muted" => Some(Some(true)),
        other if other.starts_with("no audio") || other.starts_with("telephone") => Some(None),
        _ => None,
    };
    let (state, muted) = fields
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, f)| Some((i, audio(f)?)))?;
    let joined = fields[..state].join(", ");
    let (name, me) = split_tags(&joined);
    name_like(name).then(|| Tile {
        name: name.to_owned(),
        me,
        talking: fields[state..].iter().any(|f| f.eq_ignore_ascii_case("active speaker")),
        muted,
        area: node.width.unwrap_or(0) * node.height.unwrap_or(0),
    })
}

/// The person in a row of the participants panel, and whether it's the user.
/// `None` for the waiting room and for headings such as "In the Meeting (2)".
fn participant_row(row: &AxNode) -> Option<(String, bool)> {
    let outside = |n: &AxNode| {
        n.id.as_deref()
            .is_some_and(|id| id.contains("WAITINGLIST") || id.ends_with("_Group"))
    };
    if row.any(&outside) {
        return None;
    }
    let mut first = None;
    row.walk(&mut |node, _| first = first.or(node.text()));
    let (name, me) = split_tags(first?);
    name_like(name).then(|| (name.to_owned(), me))
}

/// Removes Zoom's tags after a name, "(Host, me)", and says if one was "me".
fn split_tags(text: &str) -> (&str, bool) {
    let mut name = text.trim();
    let mut me = false;
    while let Some((rest, tags)) = name.strip_suffix(')').and_then(|n| n.rsplit_once('(')) {
        let tags: Vec<String> = tags.split(',').map(|t| t.trim().to_lowercase()).collect();
        let known = |t: &String| {
            matches!(t.as_str(), "me" | "host" | "co-host" | "guest" | "interpreter") || t.starts_with("participant id")
        };
        if !tags.iter().all(known) {
            break;
        }
        me |= tags.iter().any(|t| t == "me");
        name = rest.trim();
    }
    (name, me)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{node, text};
    use super::*;

    fn tile(label: &str) -> AxNode {
        node("AXTabGroup", label, vec![]).size(320, 180)
    }

    fn read_tiles(tiles: Vec<AxNode>) -> Reading {
        read(&[node("AXWindow", "", tiles)], Some("Priya Shah")).unwrap()
    }

    #[test]
    fn marked_speaker() {
        let reading = read_tiles(vec![
            tile("Ruiz, Ana (Host), Computer audio unmuted, Video on, Active speaker"),
            tile("Tom Reed, Computer audio muted, Video on, Reaction: Raise hand"),
            tile("Priya Shah, Computer audio muted, Video off"),
        ]);
        assert_eq!(reading.participants, ["Ruiz, Ana", "Tom Reed", "Priya Shah"]);
        assert_eq!(reading.speaking, ["Ruiz, Ana"]);
        assert_eq!((reading.me.as_deref(), reading.muted), (Some("Priya Shah"), Some(true)));
    }

    #[test]
    fn last_of_three_tiles() {
        let mut tiles = vec![
            tile("Priya Shah, Computer audio unmuted, Video on"),
            tile("Ana Ruiz, Computer audio unmuted, Video on"),
            tile("Tom Reed, Computer audio unmuted, Video on"),
        ];
        assert_eq!(read_tiles(tiles.clone()).speaking, ["Tom Reed"]);
        // a muted last tile is just the old order, but leaves one candidate
        tiles[2] = tile("Tom Reed, Computer audio muted, Video on");
        assert_eq!(read_tiles(tiles).speaking, ["Ana Ruiz"]);
    }

    #[test]
    fn speaker_view() {
        let reading = read_tiles(vec![
            tile("Ana Ruiz, Computer audio unmuted, Video on").size(1600, 900),
            tile("Priya Shah, Computer audio muted, Video on"),
            tile("Tom Reed, Computer audio unmuted, Video on"),
        ]);
        assert_eq!(reading.speaking, ["Ana Ruiz"]);
    }

    /// With two people and no mark there is nothing to go on, and none needed.
    #[test]
    fn two_people() {
        let reading = read_tiles(vec![
            tile("Priya Shah, Computer audio unmuted, Video on"),
            tile("Ana Ruiz, Computer audio unmuted, Video on"),
        ]);
        assert_eq!(reading.speaking, [] as [String; 0]);
        assert!(read(&[], None).is_none());
    }

    #[test]
    fn participants_panel_and_floating_window() {
        let row = |name: &str| node("AXRow", "", vec![text(name).nested(1)]);
        let list = node(
            "AXOutline",
            "Participants list, use arrow keys",
            vec![
                node("AXRow", "", vec![text("Waiting Room (1)").id("PList_Group")]),
                row("Ana Ruiz (Host)"),
                row("Priya Shah (Co-host, me)"),
            ],
        );
        let reading = read(&[node("AXWindow", "", vec![list, text("Talking: Ana Ruiz")])], None).unwrap();
        assert_eq!(reading.participants, ["Ana Ruiz", "Priya Shah"]);
        assert_eq!(reading.me.as_deref(), Some("Priya Shah"));
        assert_eq!(reading.speaking, ["Ana Ruiz"]);
    }
}
