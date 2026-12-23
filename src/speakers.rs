//! Who is in a call and who is talking, read from the call app's own window
//! through macOS Accessibility (`src/native/callwindow.m`).
//!
//! Each app has a pure parser from a window's element tree to a [`Reading`]. The
//! rules rely on details the apps never promised to keep, so every parser fails
//! towards reading nothing: a missing name is better than a wrong one. They are
//! adapted from Yogurt, Deino, stenly and Pipit (all MIT licensed).

mod log;
mod meet;
mod naming;
mod slack;
mod teams;
mod zoom;

use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString, c_char, c_int};
use std::fmt;
use std::mem;

use crate::config::SpeakersConfig;
pub use log::{WindowLog, read_log};
pub use naming::{Timeline, same_name, without_me};

unsafe extern "C" {
    fn accessibility_allowed() -> bool;
    fn accessibility_request();
    fn callwindow_snapshot(bundle: *const c_char, pattern: *const c_char, elements: c_int) -> *mut c_char;
    fn callwindow_release(bundle: *const c_char);
    fn native_free(string: *mut c_char);
}

/// Whether macOS lets us read other apps' windows. Cheap; the user can change
/// it at any time.
pub fn accessibility_allowed_now() -> bool {
    // SAFETY: takes no arguments and only asks the system
    unsafe { accessibility_allowed() }
}

/// Shows the macOS prompt that leads to the Accessibility settings.
pub fn ask_for_accessibility() {
    // SAFETY: takes no arguments
    unsafe { accessibility_request() }
}

/// A kind of call we can recognise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum App {
    Meet,
    Teams,
    Zoom,
    Slack,
}

/// The name used in transcripts.
impl fmt::Display for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Meet => "Google Meet",
            Self::Teams => "Microsoft Teams",
            Self::Zoom => "Zoom",
            Self::Slack => "Slack huddle",
        })
    }
}

/// A program calls happen in, and how to find its call window.
#[derive(Debug, PartialEq)]
pub struct Program {
    /// Bundle ID of the main app, which owns the windows. The microphone is often
    /// held by a helper whose ID starts with this.
    pub bundle: &'static str,
    /// The only app it hosts, or `None` for a browser. A browser using the
    /// microphone isn't necessarily in a call, so its window has to show one.
    pub app: Option<App>,
    /// Regular expression for the title or identifier of windows worth reading,
    /// empty for all.
    windows: &'static str,
    /// Most elements to read per window. Web pages are far bigger than Zoom's
    /// windows, whose video tiles come early.
    elements: c_int,
}

/// A browser: Chromium-based ones all expose the same tree.
const fn browser(bundle: &'static str) -> Program {
    Program {
        bundle,
        app: None,
        windows: r"\bMeet\b|Microsoft Teams",
        elements: 4000,
    }
}

static PROGRAMS: [Program; 8] = [
    Program {
        bundle: "us.zoom.xos",
        app: Some(App::Zoom),
        windows: r"^zm\.meeting|^Zoom Meeting|^Zoom Webinar|^zoom floating video window",
        elements: 1500,
    },
    Program {
        bundle: "com.tinyspeck.slackmacgap",
        app: Some(App::Slack),
        // a huddle can be in the main window, whatever its title
        windows: "",
        elements: 4000,
    },
    Program {
        bundle: "com.microsoft.teams2",
        app: Some(App::Teams),
        windows: "Microsoft Teams",
        elements: 4000,
    },
    browser("com.google.Chrome"),
    browser("com.brave.Browser"),
    browser("com.microsoft.edgemac"),
    browser("company.thebrowser.Browser"),
    browser("org.chromium.Chromium"),
];

impl Program {
    /// The program a process using the microphone belongs to, by bundle ID.
    pub fn from_bundle(bundle: &str) -> Option<&'static Self> {
        PROGRAMS.iter().find(|program| {
            bundle
                .strip_prefix(program.bundle)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    }

    /// Reads the program's call windows: an empty list if none is open, `None`
    /// if the program isn't running or we lack permission. Takes up to 1.5 s.
    pub fn snapshot(&self) -> Option<Vec<AxNode>> {
        if !accessibility_allowed_now() {
            return None;
        }
        let bundle = CString::new(self.bundle).ok()?;
        let pattern = CString::new(self.windows).ok()?;
        // SAFETY: both strings outlive the call, and the result is a C string we own
        let json = unsafe {
            let raw = callwindow_snapshot(bundle.as_ptr(), pattern.as_ptr(), self.elements);
            if raw.is_null() {
                return None;
            }
            let json = CStr::from_ptr(raw).to_string_lossy().into_owned();
            native_free(raw);
            json
        };
        let mut windows: Vec<AxNode> = serde_json::from_str(&json).ok()?;
        if self.app == Some(App::Slack) {
            // the rest of Slack's window is people's messages, which must not
            // end up in the window log
            windows.retain_mut(slack::keep_huddle);
        } else if self.app.is_none() {
            // nor must the titles of the browser's other tabs
            windows.retain_mut(keep_call_pages);
        }
        Some(windows)
    }

    /// Lets the program stop maintaining its element tree for us. Call when done
    /// with a series of snapshots.
    pub fn release(&self) {
        if let Ok(bundle) = CString::new(self.bundle) {
            // SAFETY: a valid C string, which is only read during the call
            unsafe { callwindow_release(bundle.as_ptr()) }
        }
    }

    /// Interprets a snapshot; `None` if no window looks like a call.
    pub fn read(&self, windows: &[AxNode], config: &SpeakersConfig, my_name: Option<&str>) -> Option<Reading> {
        match self.app {
            Some(App::Zoom) => zoom::read(windows, my_name),
            Some(App::Slack) => slack::read(windows),
            Some(App::Teams) => teams::read(windows, my_name),
            Some(App::Meet) | None => {
                meet::read(windows, &config.meet_speaking_classes).or_else(|| teams::read(windows, my_name))
            }
        }
    }
}

/// Where browser calls happen.
const CALL_SITES: [&str; 4] = [
    "https://meet.google.com/",
    "https://teams.microsoft.com/",
    "https://teams.live.com/",
    "https://teams.cloud.microsoft/",
];

/// Cuts a browser window down to its pages from a call site, dropping the tabs,
/// address bar and extensions. False if it has none.
fn keep_call_pages(window: &mut AxNode) -> bool {
    /// Moves the outermost call pages out of `nodes` into `pages`.
    fn collect(nodes: Vec<AxNode>, pages: &mut Vec<AxNode>) {
        for node in nodes {
            let url = node.url.as_deref().unwrap_or_default();
            if CALL_SITES.iter().any(|site| url.starts_with(site)) {
                pages.push(node);
            } else {
                collect(node.children, pages);
            }
        }
    }
    let mut pages = Vec::new();
    collect(mem::take(&mut window.children), &mut pages);
    window.children = pages;
    !window.children.is_empty()
}

/// One element of a window, with the short keys `callwindow.m` writes.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AxNode {
    #[serde(rename = "r")]
    pub role: String,
    #[serde(rename = "s", skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(rename = "d", skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "t", skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "v", skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(rename = "i", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "c", skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    #[serde(rename = "u", skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "w", skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(rename = "h", skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(rename = "k", skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

impl AxNode {
    /// Calls `visit` on this element and all below it, in order, with each one's
    /// ancestors, outermost first.
    fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a Self, &[&'a Self])) {
        fn go<'a>(node: &'a AxNode, up: &mut Vec<&'a AxNode>, visit: &mut impl FnMut(&'a AxNode, &[&'a AxNode])) {
            visit(node, up);
            up.push(node);
            for child in &node.children {
                go(child, up, visit);
            }
            up.pop();
        }
        go(self, &mut Vec::new(), visit);
    }

    /// Whether this element or any below it satisfies `test`.
    fn any(&self, test: &impl Fn(&Self) -> bool) -> bool {
        test(self) || self.children.iter().any(|child| child.any(test))
    }

    /// The element's label: its description, or its title.
    fn label(&self) -> &str {
        self.description
            .as_deref()
            .or(self.title.as_deref())
            .unwrap_or_default()
    }

    /// The words of a piece of text, or `None` for any other element.
    fn text(&self) -> Option<&str> {
        let is_text = matches!(self.role.as_str(), "AXStaticText" | "AXHeading");
        is_text.then(|| self.value.as_deref().or(self.title.as_deref()))?
    }

    fn has_class(&self, class: &str) -> bool {
        self.classes.iter().any(|c| c == class)
    }
}

/// What a call window showed at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub app: App,
    /// The user has joined, rather than being in a lobby or having left.
    pub in_call: bool,
    /// Identifies the meeting, if the window does: a Meet code.
    pub key: Option<String>,
    /// The user's own name as the app shows it, which can be "You".
    pub me: Option<String>,
    /// Everyone shown, the user included.
    pub participants: Vec<String>,
    /// Everyone the app marks as talking, the user included.
    pub speaking: Vec<String>,
    /// Whether the user is muted in the app.
    pub muted: Option<bool>,
}

impl Reading {
    fn new(app: App) -> Self {
        Self {
            app,
            in_call: false,
            key: None,
            me: None,
            participants: Vec::new(),
            speaking: Vec::new(),
            muted: None,
        }
    }

    /// Adds a participant, once, and whether they are talking.
    fn add(&mut self, name: &str, speaking: bool) {
        for (list, wanted) in [(&mut self.participants, true), (&mut self.speaking, speaking)] {
            if wanted && !list.iter().any(|n| same_name(n, name)) {
                list.push(name.to_owned());
            }
        }
    }
}

/// Whether text could be a person's name: short, with letters, and without
/// digits or the punctuation of times, links and phone numbers.
fn name_like(text: &str) -> bool {
    let length = text.chars().count();
    (2..=60).contains(&length)
        && text.chars().any(char::is_alphabetic)
        && !text.chars().any(|c| c.is_ascii_digit() || "+:/@|?!…".contains(c))
}

#[cfg(test)]
mod testing {
    use super::AxNode;

    /// Builds an element for parser tests.
    pub fn node(role: &str, label: &str, children: Vec<AxNode>) -> AxNode {
        AxNode {
            role: role.to_owned(),
            description: (!label.is_empty()).then(|| label.to_owned()),
            children,
            ..Default::default()
        }
    }

    /// Builds a piece of text.
    pub fn text(value: &str) -> AxNode {
        AxNode {
            role: "AXStaticText".to_owned(),
            value: Some(value.to_owned()),
            ..Default::default()
        }
    }

    impl AxNode {
        pub fn class(mut self, class: &str) -> Self {
            self.classes.push(class.to_owned());
            self
        }

        pub fn id(mut self, id: &str) -> Self {
            self.id = Some(id.to_owned());
            self
        }

        pub fn url(mut self, url: &str) -> Self {
            self.url = Some(url.to_owned());
            self
        }

        pub fn size(mut self, width: i64, height: i64) -> Self {
            (self.width, self.height) = (Some(width), Some(height));
            self
        }

        /// Wraps the element in `levels` plain groups.
        pub fn nested(self, levels: usize) -> Self {
            (0..levels).fold(self, |inner, _| node("AXGroup", "", vec![inner]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::node;
    use super::*;
    use std::slice;

    /// Helpers map to their app, but an unrelated app with a similar ID doesn't.
    #[test]
    fn programs() {
        let found = |bundle| Program::from_bundle(bundle).map(|p| p.bundle);
        assert_eq!(found("us.zoom.xos"), Some("us.zoom.xos"));
        assert_eq!(found("com.google.Chrome.helper"), Some("com.google.Chrome"));
        assert_eq!(
            found("com.tinyspeck.slackmacgap.helper"),
            Some("com.tinyspeck.slackmacgap")
        );
        assert_eq!(found("com.google.ChromeOther"), None);
        assert_eq!(found("com.example.dictation"), None);
    }

    /// Only the call's page is kept, and reads the same as before.
    #[test]
    fn other_tabs_are_dropped() {
        let page = node("AXWebArea", "", vec![node("AXButton", "Leave call", vec![])])
            .url("https://meet.google.com/abc-defg-hij");
        let mail = node("AXWebArea", "", vec![]).url("https://mail.example.com/");
        let tab = node("AXRadioButton", "Secret plan", vec![]);
        let mut window = node("AXWindow", "", vec![tab, mail.clone().nested(2), page.nested(3)]);
        let before = meet::read(slice::from_ref(&window), &[]);
        assert!(before.as_ref().unwrap().in_call);
        assert!(keep_call_pages(&mut window));
        assert!(!format!("{window:?}").contains("Secret"));
        assert_eq!(meet::read(&[window], &[]), before);
        assert!(!keep_call_pages(&mut node("AXWindow", "", vec![mail])));
    }
}
