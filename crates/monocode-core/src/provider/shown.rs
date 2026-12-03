//! What a turn's stream has already shown, kept without a second copy of the
//! streamed text.

use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Bytes of a block's newest text kept verbatim. A resent snapshot that trims
/// or lags the stream by less than this is still recognised as shown.
const TAIL: usize = 1024;

/// A text's length and running digest: enough to recognise it again.
#[derive(Clone, Default)]
pub(super) struct Fingerprint {
    len: usize,
    digest: Sha256,
}

impl Fingerprint {
    fn of(text: &str) -> Self {
        let mut fingerprint = Self::default();
        fingerprint.push(text);
        fingerprint
    }

    fn push(&mut self, text: &str) {
        self.len += text.len();
        self.digest.update(text);
    }

    fn starts(&self, text: &str) -> bool {
        self.len == 0
            || text
                .get(..self.len)
                .is_some_and(|head| Sha256::digest(head) == self.digest.clone().finalize())
    }

    fn is(&self, text: &str) -> bool {
        text.len() == self.len && self.starts(text)
    }
}

/// One stream key's text so far: a fingerprint of all but its newest bytes.
#[derive(Default)]
pub(super) struct Shown {
    head: Fingerprint,
    tail: String,
}

impl Shown {
    pub(super) fn len(&self) -> usize {
        self.head.len + self.tail.len()
    }

    pub(super) fn push(&mut self, text: &str) {
        self.tail.push_str(text);
        if self.tail.len() > 2 * TAIL {
            let cut = self.tail.floor_char_boundary(self.tail.len() - TAIL);
            self.head.push(&self.tail[..cut]);
            self.tail.drain(..cut);
            if self.tail.capacity() > 4 * TAIL {
                self.tail.shrink_to(2 * TAIL);
            }
        }
    }

    /// The part of `snapshot`, the key's full text, not shown yet. Tokens
    /// append verbatim; a snapshot that does not continue what was shown is
    /// new text.
    pub(super) fn remainder<'a>(&self, snapshot: &'a str) -> &'a str {
        if self.head.starts(snapshot) {
            let rest = &snapshot[self.head.len..];
            if let Some(new) = rest.strip_prefix(self.tail.as_str()) {
                return new;
            }
            if self.tail.starts_with(rest) {
                return "";
            }
        }
        snapshot
    }

    #[cfg(test)]
    pub(super) fn kept_bytes(&self) -> usize {
        self.tail.capacity()
    }
}

/// The text blocks of one Claude message, so a frame that repeats a block
/// adds nothing. Streamed blocks are keyed by content block index.
#[derive(Default)]
pub(super) struct Blocks {
    streamed: HashMap<u64, Fingerprint>,
    framed: Vec<Fingerprint>,
}

impl Blocks {
    pub(super) fn stream(&mut self, index: u64, delta: &str) {
        self.streamed.entry(index).or_default().push(delta);
    }

    pub(super) fn frame(&mut self, text: &str) {
        self.framed.push(Fingerprint::of(text));
    }

    pub(super) fn contains(&self, text: &str) -> bool {
        self.streamed
            .values()
            .chain(&self.framed)
            .any(|f| f.is(text))
    }

    pub(super) fn clear(&mut self) {
        self.streamed.clear();
        self.framed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the stream did before it dropped the text: the full text per key.
    fn remainder_of_full_text<'a>(already: &str, snapshot: &'a str) -> &'a str {
        if let Some(suffix) = snapshot.strip_prefix(already) {
            suffix
        } else if already.starts_with(snapshot) {
            ""
        } else {
            snapshot
        }
    }

    #[test]
    fn short_texts_behave_as_tokens_and_snapshots() {
        let mut shown = Shown::default();
        shown.push("Hello");
        assert_eq!(shown.remainder("Hello world"), " world");
        assert_eq!(shown.remainder("Hello"), "");
        assert_eq!(shown.remainder("Hell"), "");
        assert_eq!(shown.remainder("Bye"), "Bye");
        assert_eq!(Shown::default().remainder("Hi"), "Hi");
    }

    #[test]
    fn snapshots_match_the_full_text_rule_on_long_streams() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % bound
        };
        let words = ["a", "lorem ", "é", "漢字", "🙂", "\n", "  ", "ipsum"];
        for _ in 0..12 {
            let mut full = String::from("start ");
            let mut shown = Shown::default();
            shown.push(&full);
            for _ in 0..300 {
                let mut piece = String::new();
                for _ in 0..1 + next(60) {
                    piece.push_str(words[next(words.len())]);
                }
                let snapshot = match next(6) {
                    0 => format!("{full}{piece}"),
                    1 => full.clone(),
                    2 => full[..full.floor_char_boundary(full.len() - next(TAIL).min(full.len()))]
                        .to_owned(),
                    3 => format!("#{piece}"),
                    4 => format!("x{}", &full[..full.floor_char_boundary(3 * TAIL)]),
                    _ => {
                        full.push_str(&piece);
                        shown.push(&piece);
                        continue;
                    }
                };
                let expected = remainder_of_full_text(&full, &snapshot);
                assert_eq!(shown.remainder(&snapshot), expected);
                full.push_str(expected);
                shown.push(expected);
                assert_eq!(shown.len(), full.len());
            }
        }
    }

    #[test]
    fn a_long_stream_keeps_only_a_short_tail() {
        let mut shown = Shown::default();
        for _ in 0..10_000 {
            shown.push("streamed text ");
        }
        shown.push(&"one large snapshot ".repeat(10_000));
        assert_eq!(shown.len(), 14 * 10_000 + 19 * 10_000);
        assert!(shown.kept_bytes() <= 4 * TAIL, "{}", shown.kept_bytes());
    }

    #[test]
    fn blocks_recognise_a_streamed_or_framed_block_whole() {
        let mut blocks = Blocks::default();
        let long = "x".repeat(3 * TAIL);
        blocks.stream(0, &long[..TAIL]);
        blocks.stream(0, &long[TAIL..]);
        blocks.frame("Found it.");
        assert!(blocks.contains(&long));
        assert!(blocks.contains("Found it."));
        assert!(!blocks.contains(&long[1..]));
        assert!(!blocks.contains("Found"));
        blocks.clear();
        assert!(!blocks.contains("Found it."));
    }
}
