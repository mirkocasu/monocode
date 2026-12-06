//! The plain maps and sets the view keeps by source row index. Prepending
//! older turns, dropping them, replacing the history and suspending the view
//! each touch all of them, so each does so through one method here.
use super::*;

#[derive(Default)]
pub(super) struct Indexed {
    /// Messages entering the chat, by source start.
    pub entrances: HashMap<usize, Instant>,
    /// The emoji a Mono answered a prompt with, by the prompt's start.
    pub reactions: HashMap<usize, (String, Option<Instant>)>,
    pub note_pending: HashSet<usize>,
    pub note_error: HashMap<usize, String>,
    /// Each work phase's tile, its own view so a hover redraws only it.
    pub phase_tiles: HashMap<usize, Entity<crate::phase_tile::PhaseTile>>,
    /// Each reply's "worked for" tile, keyed by turn.
    pub work_tiles: HashMap<usize, Entity<crate::phase_tile::PhaseTile>>,
    pub expanded: HashSet<usize>,
    /// User messages opened past their four-line clamp, by start.
    pub expanded_prompts: HashSet<usize>,
    /// Collapsed user messages whose later chunks are hidden, by start.
    pub clamped_prompts: HashSet<usize>,
    pub phases: HashMap<usize, bool>,
    pub phase_scrolls: HashMap<usize, live_phase::LiveScroll>,
    pub windowed_phases: HashSet<usize>,
    pub work_folds: HashMap<usize, bool>,
    pub reveals: HashMap<usize, PacedText>,
    pub fold_targets: HashMap<usize, Option<usize>>,
    pub step_queue: HashMap<usize, Instant>,
    pub seen_steps: HashSet<usize>,
    pub elapsed: HashMap<usize, std::time::Duration>,
    pub prepared_parsers: HashMap<usize, MarkdownParser>,
    /// Placed visuals by id: their message's start and document.
    pub published: visuals::Published,
}

type Renumber<'a> = &'a dyn Fn(usize) -> Option<usize>;

pub(super) fn map<V>(map: &mut HashMap<usize, V>, f: Renumber) {
    *map = std::mem::take(map)
        .into_iter()
        .filter_map(|(row, value)| Some((f(row)?, value)))
        .collect();
}
fn set(set: &mut HashSet<usize>, f: Renumber) {
    *set = std::mem::take(set).into_iter().filter_map(f).collect();
}

impl Indexed {
    /// Follows the source rows to their new numbers; `None` drops a row's state.
    pub(super) fn renumber(&mut self, f: Renumber) {
        map(&mut self.entrances, f);
        map(&mut self.reactions, f);
        map(&mut self.note_error, f);
        set(&mut self.note_pending, f);
        map(&mut self.phase_tiles, f);
        map(&mut self.work_tiles, f);
        set(&mut self.expanded, f);
        set(&mut self.expanded_prompts, f);
        set(&mut self.clamped_prompts, f);
        map(&mut self.phases, f);
        map(&mut self.phase_scrolls, f);
        set(&mut self.windowed_phases, f);
        map(&mut self.work_folds, f);
        map(&mut self.reveals, f);
        map(&mut self.fold_targets, f);
        for target in self.fold_targets.values_mut() {
            *target = target.and_then(f);
        }
        map(&mut self.step_queue, f);
        set(&mut self.seen_steps, f);
        map(&mut self.elapsed, f);
        map(&mut self.prepared_parsers, f);
        self.published.renumber(f);
    }

    /// The history is replaced by `len` rows, old rows' state gone with them.
    /// What the reader set on a row that stays is kept; what rebuilding the
    /// rows produces starts over.
    pub(super) fn replaced(&mut self, len: usize) {
        let below = |row: &usize| *row < len;
        self.reactions.retain(|row, _| below(row));
        self.note_error.retain(|row, _| below(row));
        self.phase_tiles.retain(|row, _| below(row));
        self.work_tiles.retain(|row, _| below(row));
        self.expanded.retain(below);
        self.expanded_prompts.retain(below);
        self.clamped_prompts.retain(below);
        self.phases.retain(|row, _| below(row));
        self.windowed_phases.retain(below);
        self.work_folds.retain(|row, _| below(row));
        self.fold_targets.retain(|row, _| below(row));
        self.step_queue.retain(|row, _| below(row));
        self.seen_steps.retain(below);
        self.elapsed.retain(|row, _| below(row));
        self.entrances.clear();
        self.phase_scrolls.clear();
        self.reveals.clear();
        self.prepared_parsers.clear();
        self.published.clear();
    }

    /// What a rebuild leaves of the state it produces: the tiles and scrolls
    /// of the phases and replies whose rows it still shows.
    pub(super) fn retain_shown(&mut self, phases: &HashSet<usize>, turns: &HashSet<usize>) {
        self.phase_tiles.retain(|group, _| phases.contains(group));
        self.phase_scrolls.retain(|group, _| phases.contains(group));
        self.work_tiles.retain(|turn, _| turns.contains(turn));
    }

    /// An inactive view gives back what rows rebuild and keeps what the
    /// reader set.
    pub(super) fn release(&mut self) {
        self.entrances = HashMap::new();
        self.phase_tiles = HashMap::new();
        self.work_tiles = HashMap::new();
        self.phase_scrolls = HashMap::new();
        self.reveals = HashMap::new();
        self.prepared_parsers = HashMap::new();
        self.published.clear();
    }
}
