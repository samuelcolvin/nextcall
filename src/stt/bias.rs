//! Boosts known terms while decoding, so that a name the model would write as
//! "LockFire" comes out as "Logfire".
//!
//! A piece that starts or continues a term has [`BOOST`] added to its score. The
//! decoder undoes a boosted word that doesn't become a term and writes it again
//! without the boost, so a boost never leaves half a term in the text.

/// Added to the score (a logit) of a piece that starts or continues a term. On
/// five test calls 2 corrected seven names and changed nothing else, 3 also
/// deleted a word, and 6 repeated one term until the window was full.
const BOOST: f32 = 2.0;

/// The terms to boost.
#[derive(Debug, Default)]
pub struct Bias {
    /// Each as lowercase letters and digits, the form [`extend`] gives a word.
    terms: Vec<String>,
}

/// What the decoder should do about a boosted word after writing a piece.
#[derive(Debug, PartialEq, Eq)]
pub enum Boosted {
    /// No boost changed this piece and none is being followed.
    No,
    /// A boost chose a piece of the word, which is not yet a term: keep following.
    Open,
    /// The word is now a term, so the boost was right.
    Term,
    /// The word can no longer become a term: go back to where the boost began.
    Undo,
}

impl Bias {
    /// `terms` are single words; anything but their letters and digits is ignored.
    pub fn new(terms: &[String]) -> Self {
        let terms = terms.iter().map(|term| extend("", term).0);
        Self {
            terms: terms.filter(|term| !term.is_empty()).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// The token to write next: `plain`, the one with the highest of `logits`,
    /// unless a piece that fits a term comes within [`BOOST`] of it. `word` is
    /// the word written so far, from [`extend`].
    pub fn choose(&self, logits: &[f32], vocab: &[String], word: &str, plain: usize) -> usize {
        if self.is_empty() {
            return plain;
        }
        let fits = |token: usize| vocab.get(token).is_some_and(|piece| self.fits(word, piece));
        let mut best = (plain, logits[plain] + if fits(plain) { BOOST } else { 0.0 });
        for (token, &score) in logits.iter().enumerate() {
            if score + BOOST > best.1 && token != plain && fits(token) {
                best = (token, score + BOOST);
            }
        }
        best.0
    }

    /// Whether `piece` starts a term or continues one that `word` has begun.
    fn fits(&self, word: &str, piece: &str) -> bool {
        // special tokens and single bytes
        if piece.starts_with('<') {
            return false;
        }
        let (after, new) = extend(word, piece);
        let grew = after.len() > if new { 0 } else { word.len() };
        // a term straight after itself is how a strong boost fills a window
        let repeats = new && self.terms.iter().any(|term| term == word && term.starts_with(&after));
        // "▁fire" after "log": boosting it as the start of "Firecrawl" would cancel the boost
        // of the "fire" that completes "Logfire", so with many terms few would be completed
        let joined = format!("{word}{after}");
        let splits = new && !word.is_empty() && self.terms.iter().any(|term| term.starts_with(&joined));
        grew && !repeats && !splits && self.terms.iter().any(|term| term.starts_with(&after))
    }

    /// Judges the word after a piece was written. `after` and `new` are what
    /// [`extend`] gave for the piece, or `("", true)` at the end of the text.
    /// `open` says that a boosted word is being followed, and `boosted` that
    /// this piece was not the plain choice.
    pub fn follow(&self, after: &str, new: bool, open: bool, boosted: bool) -> Boosted {
        let term = self.terms.iter().any(|term| term == after);
        let partial = self.terms.iter().any(|term| term.starts_with(after));
        match (open, boosted) {
            // the boosted word ended before it was a term
            (true, _) if new => Boosted::Undo,
            (true, _) | (false, true) if term => Boosted::Term,
            (true, _) if !partial => Boosted::Undo,
            (true, _) | (false, true) => Boosted::Open,
            (false, false) => Boosted::No,
        }
    }
}

/// The word being written after `piece` is added to `word`, as lowercase letters
/// and digits, and whether the piece began a new word. Pieces that begin a word
/// start with "▁".
pub fn extend(word: &str, piece: &str) -> (String, bool) {
    let (new, rest) = match piece.strip_prefix('\u{2581}') {
        Some(rest) => (true, rest),
        None => (false, piece),
    };
    let mut after = if new { String::new() } else { word.to_owned() };
    after.extend(
        rest.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase),
    );
    (after, new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bias() -> Bias {
        Bias::new(&["Logfire".to_owned(), "PostHog".to_owned()])
    }

    fn vocab() -> Vec<String> {
        [
            "<|x|>",
            "\u{2581}Lock",
            "\u{2581}Log",
            "Fire",
            "fire",
            "\u{2581}the",
            ",",
            "\u{2581}log",
        ]
        .map(str::to_owned)
        .into()
    }

    #[test]
    fn words() {
        assert_eq!(extend("", "\u{2581}Log"), ("log".to_owned(), true));
        assert_eq!(extend("log", "fire,"), ("logfire".to_owned(), false));
        assert_eq!(extend("logfire", "\u{2581}the"), ("the".to_owned(), true));
        assert_eq!(extend("log", ","), ("log".to_owned(), false));
    }

    /// A piece of a term wins when it is within the boost, and not otherwise.
    #[test]
    fn choosing() {
        let (bias, vocab) = (bias(), vocab());
        // "Lock" leads "Log" by 1.5
        let close = [0.0, 5.0, 3.5, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(bias.choose(&close, &vocab, "the", 1), 2);
        let far = [0.0, 5.0, 2.5, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(bias.choose(&far, &vocab, "the", 1), 1);
        // "fire" continues "log", but nothing continues "lock"
        let fire = [0.0, 0.0, 0.0, 5.0, 4.0, 0.0, 0.0, 0.0];
        assert_eq!(bias.choose(&fire, &vocab, "log", 3), 3);
        assert_eq!(bias.choose(&fire, &vocab, "lock", 3), 3);
        // a special token is never boosted, nor anything without terms
        assert_eq!(
            bias.choose(&[4.9, 5.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], &vocab, "the", 1),
            1
        );
        assert_eq!(Bias::default().choose(&close, &vocab, "the", 1), 1);
    }

    /// "Logfire" is not boosted straight after "Logfire".
    #[test]
    fn no_repeats() {
        let (bias, vocab) = (bias(), vocab());
        let scores = [0.0, 0.0, 4.0, 0.0, 0.0, 5.0, 0.0, 0.0];
        assert_eq!(bias.choose(&scores, &vocab, "logfire", 5), 5);
        assert_eq!(bias.choose(&scores, &vocab, "posthog", 5), 2);
    }

    /// A new word is not boosted as the start of one term where, joined to the
    /// word before, it would complete another. Measured on 37 calls: with 143
    /// terms "Logfire" was written "log fire" twice as often as with 10.
    #[test]
    fn no_split_terms() {
        let bias = Bias::new(&["Logfire".to_owned(), "Firecrawl".to_owned()]);
        assert!(bias.fits("the", "\u{2581}Fire"));
        assert!(!bias.fits("log", "\u{2581}Fire"));
        assert!(bias.fits("log", "fire"));
        let vocab: Vec<String> = ["\u{2581}fire", "fire", "\u{2581}the"].map(str::to_owned).into();
        // "▁fire" leads "fire" by 1
        assert_eq!(bias.choose(&[5.0, 4.0, 0.0], &vocab, "log", 0), 1);
        assert_eq!(bias.choose(&[5.0, 4.0, 0.0], &vocab, "the", 0), 0);
    }

    #[test]
    fn following() {
        let bias = bias();
        assert_eq!(bias.follow("the", true, false, false), Boosted::No);
        assert_eq!(bias.follow("log", true, false, true), Boosted::Open);
        assert_eq!(bias.follow("logfire", false, true, false), Boosted::Term);
        // completed by a boost on a word the model began itself
        assert_eq!(bias.follow("logfire", false, false, true), Boosted::Term);
        // "logs", a new word, and the end of the text
        assert_eq!(bias.follow("logs", false, true, false), Boosted::Undo);
        assert_eq!(bias.follow("the", true, true, false), Boosted::Undo);
        assert_eq!(bias.follow("", true, true, false), Boosted::Undo);
        // punctuation leaves the word as it was
        assert_eq!(bias.follow("log", false, true, false), Boosted::Open);
    }
}
