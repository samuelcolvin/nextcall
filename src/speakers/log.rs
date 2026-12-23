//! A recording of a call window over time, kept beside the call's audio.
//!
//! It holds the elements as the app showed them rather than our interpretation,
//! so once a parser is fixed for a changed app, past calls can be named again.
//! One JSON line per snapshot, with only the elements that changed.

use anyhow::{Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use super::AxNode;

/// Position of an element: its index among its siblings, from the window down.
type Position = Vec<u32>;

/// All elements by position, each without its children. Sorted order is the
/// order of the tree, parents first.
type Flat = BTreeMap<Position, AxNode>;

/// One line of the file.
#[derive(Serialize, Deserialize)]
struct Line {
    /// Seconds since the recording started.
    t: f64,
    /// False if the window couldn't be read; `set` and `del` are then empty.
    ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    set: Vec<(Position, AxNode)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    del: Vec<Position>,
}

/// Writes the file during a call.
pub struct WindowLog {
    file: File,
    previous: Flat,
}

impl WindowLog {
    /// Creates the file, replacing any existing one.
    pub fn create(path: &Path) -> AnyhowResult<Self> {
        let file = OpenOptions::new().create(true).write(true).truncate(true).open(path);
        Ok(Self {
            file: file.with_context(|| format!("creating {}", path.display()))?,
            previous: Flat::new(),
        })
    }

    /// Adds a snapshot taken at `t` seconds, or `None` if it failed.
    pub fn record(&mut self, t: f64, windows: Option<&[AxNode]>) -> AnyhowResult<()> {
        let mut line = Line {
            t: (t * 1000.0).round() / 1000.0,
            ok: windows.is_some(),
            set: Vec::new(),
            del: Vec::new(),
        };
        if let Some(windows) = windows {
            let mut flat = Flat::new();
            flatten(windows, &mut Vec::new(), &mut flat);
            let gone = self.previous.keys().filter(|p| !flat.contains_key(*p));
            line.del = gone.cloned().collect();
            let changed = flat.iter().filter(|(p, node)| self.previous.get(*p) != Some(node));
            line.set = changed.map(|(p, node)| (p.clone(), node.clone())).collect();
            self.previous = flat;
        }
        let mut json = serde_json::to_vec(&line)?;
        json.push(b'\n');
        self.file.write_all(&json).context("writing the window log")
    }
}

/// Reads a file back, turning each snapshot into a value with `parse`. Snapshots
/// that couldn't be read, or that `parse` rejects, give `None`.
pub fn read_log<T: Clone>(path: &Path, parse: impl Fn(&[AxNode]) -> Option<T>) -> AnyhowResult<Vec<(f64, Option<T>)>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut flat = Flat::new();
    let mut current = parse(&[]);
    let mut out = Vec::new();
    for line in BufReader::new(file).lines() {
        // a crash can leave the last line incomplete
        let Ok(line) = serde_json::from_str::<Line>(&line?) else {
            break;
        };
        if !line.set.is_empty() || !line.del.is_empty() {
            for position in &line.del {
                flat.remove(position);
            }
            flat.extend(line.set);
            current = parse(&rebuild(&flat));
        }
        out.push((line.t, current.clone().filter(|_| line.ok)));
    }
    Ok(out)
}

fn flatten(nodes: &[AxNode], position: &mut Position, flat: &mut Flat) {
    for (i, node) in (0..).zip(nodes) {
        position.push(i);
        let own = AxNode {
            role: node.role.clone(),
            subrole: node.subrole.clone(),
            description: node.description.clone(),
            title: node.title.clone(),
            value: node.value.clone(),
            id: node.id.clone(),
            classes: node.classes.clone(),
            url: node.url.clone(),
            width: node.width,
            height: node.height,
            children: Vec::new(),
        };
        flat.insert(position.clone(), own);
        flatten(&node.children, position, flat);
        position.pop();
    }
}

/// The reverse of [`flatten`].
fn rebuild(flat: &Flat) -> Vec<AxNode> {
    /// Adds `node` `depth` levels down, below the last element of each level:
    /// in sorted order its parent is always the latest one.
    fn add(siblings: &mut Vec<AxNode>, depth: usize, node: &AxNode) {
        if depth == 0 {
            siblings.push(node.clone());
        } else if let Some(parent) = siblings.last_mut() {
            add(&mut parent.children, depth - 1, node);
        }
    }
    let mut windows = Vec::new();
    for (position, node) in flat {
        add(&mut windows, position.len().saturating_sub(1), node);
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::super::testing::{node, text};
    use super::*;
    use std::{env, fs, process};

    /// Everything recorded comes back, through changes, removals and gaps.
    #[test]
    fn round_trip() {
        let frames = [
            Some(vec![node(
                "AXWindow",
                "a",
                vec![text("Ana"), node("AXGroup", "", vec![text("Tom")])],
            )]),
            Some(vec![node(
                "AXWindow",
                "a",
                vec![text("Ana"), node("AXGroup", "", vec![text("Tom")])],
            )]),
            None,
            Some(vec![node(
                "AXWindow",
                "a",
                vec![node("AXGroup", "", vec![text("Tom").class("x")])],
            )]),
            Some(vec![]),
            Some(vec![node(
                "AXWindow",
                "b",
                (0..12).map(|i| text(&i.to_string())).collect(),
            )]),
        ];
        let path = env::temp_dir().join(format!("nextcall-windows-{}.jsonl", process::id()));
        let mut log = WindowLog::create(&path).unwrap();
        for (i, frame) in (0..).zip(&frames) {
            log.record(f64::from(i) / 4.0, frame.as_deref()).unwrap();
        }
        // an incomplete last line, as after a crash
        log.file.write_all(b"{\"t\":").unwrap();
        let read = read_log(&path, |windows| Some(windows.to_vec())).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(read.len(), frames.len());
        for (i, ((t, read), frame)) in (0..).zip(read.iter().zip(&frames)) {
            assert_eq!(*t, f64::from(i) / 4.0);
            assert_eq!(read, frame);
        }
    }
}
