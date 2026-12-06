//! Row identity: which source message a row shows, and where among that
//! message's rows it sits. The derived order is the order rows keep inside a
//! message.
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub(crate) enum Slot {
    WorkLine,
    Phase,
    Tool,
    Reasoning,
    /// The dithered break before a Mono reply's second text.
    Divider,
    /// The n-th markdown or text row of a message.
    Prose(usize),
    /// A queued message's bubble, by its index in `pending`.
    Pending(usize),
    /// A saved document card after a Mono run, by its order in the run.
    Document(usize),
    /// A launched session's card after a Mono run, by its order in the run.
    Launch(usize),
    LiveStatus,
    Actions,
    Draft,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub(crate) struct RowKey {
    /// The source row the message starts at.
    pub at: usize,
    pub slot: Slot,
}

impl RowKey {
    pub(crate) const fn new(at: usize, slot: Slot) -> Self {
        Self { at, slot }
    }
    pub(crate) const fn prose(at: usize, n: usize) -> Self {
        Self::new(at, Slot::Prose(n))
    }
    /// The saved draft shows no source row, so its `at` never equals one.
    pub(crate) const DRAFT: Self = Self::new(usize::MAX, Slot::Draft);
    /// The transient live status row belongs to no source row.
    pub(crate) const LIVE_STATUS: Self = Self::new(usize::MAX - 1, Slot::LiveStatus);

    pub(crate) fn is_first_prose(self) -> bool {
        self.slot == Slot::Prose(0)
    }
    /// The key of the row that opens the markdown block `chunk` rows above
    /// this one, which names the block a split code fence or table belongs to.
    pub(crate) fn block_start(self, chunk: usize) -> Self {
        match self.slot {
            Slot::Prose(n) => Self::prose(self.at, n.saturating_sub(chunk)),
            _ => self,
        }
    }
    /// The key after the source rows are renumbered by `f`; `None` when its
    /// row is gone. The saved draft belongs to no source row.
    pub(crate) fn renumbered(self, f: impl Fn(usize) -> Option<usize>) -> Option<Self> {
        if matches!(self.slot, Slot::Draft | Slot::LiveStatus) {
            return Some(self);
        }
        Some(Self::new(f(self.at)?, self.slot))
    }
}

impl crate::markdown::CacheKey for RowKey {
    fn message(self) -> usize {
        self.at
    }
    fn block_start(self, chunk: usize) -> Self {
        RowKey::block_start(self, chunk)
    }
}

impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{:?}", self.at, self.slot)
    }
}

/// The prompt a scroll anchor or entrance rise belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PromptAnchor {
    Prompt(usize),
    /// The saved draft, which is not a source prompt.
    Draft,
}
impl PromptAnchor {
    pub(super) fn prompt(self) -> Option<usize> {
        match self {
            Self::Prompt(at) => Some(at),
            Self::Draft => None,
        }
    }
    pub(super) fn renumbered(self, f: impl Fn(usize) -> Option<usize>) -> Option<Self> {
        match self {
            Self::Prompt(at) => f(at).map(Self::Prompt),
            Self::Draft => Some(Self::Draft),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_order_the_rows_of_a_message() {
        let order = [
            Slot::WorkLine,
            Slot::Phase,
            Slot::Tool,
            Slot::Reasoning,
            Slot::Divider,
            Slot::Prose(0),
            Slot::Prose(70),
            Slot::Pending(0),
            Slot::Document(0),
            Slot::Document(70),
            Slot::Launch(0),
            Slot::Actions,
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn renumbering_leaves_the_draft_alone() {
        assert_eq!(
            RowKey::DRAFT.renumbered(|_| None),
            Some(RowKey::DRAFT),
            "the draft is not a source row"
        );
        assert_eq!(
            RowKey::prose(3, 1).renumbered(|at| Some(at + 10)),
            Some(RowKey::prose(13, 1))
        );
        assert_eq!(RowKey::prose(3, 1).renumbered(|_| None), None);
    }

    #[test]
    fn a_split_block_is_named_by_its_first_row() {
        assert_eq!(RowKey::prose(2, 5).block_start(3), RowKey::prose(2, 2));
        assert_eq!(RowKey::prose(2, 1).block_start(3), RowKey::prose(2, 0));
    }
}
