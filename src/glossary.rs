//! The glossary: names and jargon the speech model misspells, kept in
//! `glossary.txt` at the top of the transcripts repo, one term per line.
//!
//! Gemini proposes additions and removals with each summary
//! ([`crate::summary`]), and the terms are boosted when later calls are
//! transcribed ([`crate::stt`]). The file can be edited by hand; lines that
//! aren't valid terms are dropped the next time it is written.

use anyhow::{Context, Result as AnyhowResult};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Name of the file within the transcripts repo.
pub const FILE: &str = "glossary.txt";
/// Most terms kept. Every term is sent to Gemini with each call.
const MAX_TERMS: usize = 300;
/// Most terms one call may add, so one bad answer can't fill the glossary.
const MAX_ADDED: usize = 20;
/// Fewest letters and digits in a word for it to be boosted or have its case
/// corrected. Shorter ones, such as "AI", are too easily heard in other words.
const MIN_LETTERS: usize = 4;

/// The terms, sorted without regard to case.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Glossary {
    terms: Vec<String>,
}

/// Changes to the glossary that Gemini proposed after a call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Edit {
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

impl Glossary {
    /// Reads the glossary of the transcripts repo at `repo`. Empty if there is
    /// no file yet.
    pub fn read(repo: &Path) -> Self {
        Self::parse(&fs::read_to_string(repo.join(FILE)).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut glossary = Self::default();
        for line in text.lines() {
            glossary.insert(line);
        }
        glossary
    }

    /// Replaces the file in the transcripts repo at `repo`.
    pub fn write(&self, repo: &Path) -> AnyhowResult<()> {
        let path = repo.join(FILE);
        fs::write(&path, self.terms.join("\n") + "\n").with_context(|| format!("writing {}", path.display()))
    }

    pub fn terms(&self) -> &[String] {
        &self.terms
    }

    /// Adds a term unless it is invalid, already there or the glossary is full.
    fn insert(&mut self, term: &str) -> bool {
        let term = term.split_whitespace().collect::<Vec<_>>().join(" ");
        let known = self.terms.iter().any(|t| t.to_lowercase() == term.to_lowercase());
        let add = valid(&term) && !known && self.terms.len() < MAX_TERMS;
        if add {
            self.terms.push(term);
            self.terms
                .sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
        }
        add
    }

    /// Makes Gemini's changes, removals first, and says whether anything changed.
    /// At most [`MAX_ADDED`] terms are added.
    pub fn apply(&mut self, edit: &Edit) -> bool {
        let before = self.terms.clone();
        let removed = |term: &String| {
            edit.remove
                .iter()
                .any(|r| r.trim().to_lowercase() == term.to_lowercase())
        };
        self.terms.retain(|term| !removed(term));
        let mut added = 0;
        for term in &edit.add {
            added += usize::from(added < MAX_ADDED && self.insert(term));
        }
        self.terms != before
    }

    /// The words of the terms that have at least [`MIN_LETTERS`] letters or
    /// digits, as written.
    fn words(&self) -> impl Iterator<Item = &str> {
        let words = self.terms.iter().flat_map(|term| term.split(' '));
        words.filter(|word| word.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_LETTERS)
    }

    /// The words to boost while transcribing, for [`crate::stt::Transcriber::load`].
    pub fn boosted(&self) -> Vec<String> {
        self.words().map(str::to_owned).collect()
    }

    /// The glossary's spelling of each word that is only letters and digits, by
    /// its lowercase form.
    pub fn casing(&self) -> Casing {
        let plain = self.words().filter(|word| word.chars().all(char::is_alphanumeric));
        Casing(plain.map(|word| (word.to_lowercase(), word.to_owned())).collect())
    }
}

/// Whether text can be a term: a name of one to three words, at most 40
/// characters, with a letter and no punctuation beyond what names have.
fn valid(term: &str) -> bool {
    (2..=40).contains(&term.chars().count())
        && term.split(' ').count() <= 3
        && term.chars().any(char::is_alphabetic)
        && term.chars().all(|c| c.is_alphanumeric() || " .-'&+".contains(c))
}

/// Gives words of a transcript the capitals the glossary has: boosting matches
/// without regard to case, so it can produce "logfire" or "LogFire".
pub struct Casing(HashMap<String, String>);

impl Casing {
    /// `text` with each whole word that is in the glossary spelled as there.
    pub fn fix(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            let word = first.is_alphanumeric();
            let end = rest.find(|c: char| c.is_alphanumeric() != word).unwrap_or(rest.len());
            let (run, tail) = rest.split_at(end);
            let spelled = self.0.get(&run.to_lowercase()).filter(|_| word);
            out.push_str(spelled.map_or(run, String::as_str));
            rest = tail;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process};

    fn edit(add: &[&str], remove: &[&str]) -> Edit {
        Edit {
            add: add.iter().map(|&t| t.to_owned()).collect(),
            remove: remove.iter().map(|&t| t.to_owned()).collect(),
        }
    }

    /// The file is sorted, without duplicates or lines that aren't terms.
    #[test]
    fn parsing() {
        let glossary = Glossary::parse("Logfire\n\n acme  Corp \nlogfire\n# a comment\nhttps://example.com\nAI\n");
        assert_eq!(glossary.terms(), ["acme Corp", "AI", "Logfire"]);
    }

    #[test]
    fn editing() {
        let mut glossary = Glossary::parse("Logfyre\nAcme\n");
        assert!(glossary.apply(&edit(&["Logfire", "acme", "x", "a\nb: c"], &[" logfyre "])));
        assert_eq!(glossary.terms(), ["Acme", "Logfire"]);
        // nothing new: the file needn't be written
        assert!(!glossary.apply(&edit(&["ACME"], &["Other"])));
        // one call can't add more than twenty
        let many: Vec<String> = (0..30).map(|i| format!("Term{}", "x".repeat(i + 1))).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(glossary.apply(&edit(&many, &[])));
        assert_eq!(glossary.terms().len(), 22);
    }

    #[test]
    fn full_glossary() {
        let terms: Vec<String> = (0..MAX_TERMS)
            .map(|i| format!("Term{}{}", "x".repeat(i % 20), "y".repeat(i / 20)))
            .collect();
        let mut glossary = Glossary::parse(&terms.join("\n"));
        assert_eq!(glossary.terms().len(), MAX_TERMS);
        assert!(!glossary.apply(&edit(&["Logfire"], &[])));
    }

    /// Short words are neither boosted nor recased, and a word with punctuation
    /// is boosted but not recased.
    #[test]
    fn words_and_casing() {
        let glossary = Glossary::parse("Logfire\nAcme AI\npre-commit\nSSO\n");
        assert_eq!(glossary.boosted(), ["Acme", "Logfire", "pre-commit"]);
        let casing = glossary.casing();
        assert_eq!(
            casing.fix("on LogFire, logfire's and logfires; ACME ai, Pre-commit."),
            "on Logfire, Logfire's and logfires; Acme ai, Pre-commit."
        );
        assert_eq!(casing.fix(""), "");
    }

    #[test]
    fn files() {
        let repo = env::temp_dir().join(format!("nextcall-glossary-{}", process::id()));
        fs::create_dir_all(&repo).unwrap();
        assert_eq!(Glossary::read(&repo), Glossary::default());
        let glossary = Glossary::parse("Logfire\nAcme\n");
        glossary.write(&repo).unwrap();
        assert_eq!(fs::read_to_string(repo.join(FILE)).unwrap(), "Acme\nLogfire\n");
        assert_eq!(Glossary::read(&repo), glossary);
        fs::remove_dir_all(&repo).unwrap();
    }
}
