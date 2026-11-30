//! How much text the editor's features take on before they give up. Whether
//! a file opens at all is decided by core (`monocode_core::files::document`),
//! and the diff highlighter has its own cap in `crate::syntax`.
use std::time::Duration;

/// Larger files are highlighted but not linted.
pub(super) const MAX_LINT_BYTES: usize = 512 * 1024;
/// A side of a review diff longer than this is shown without colours.
pub(crate) const MAX_DIFF_HIGHLIGHT_CHARS: usize = 250_000;
/// The budget of a QuickJS search, completion or format.
pub(super) const QUICKJS_MEMORY: usize = 256 * 1024 * 1024;
pub(super) const QUICKJS_TIME: Duration = Duration::from_secs(3);
pub(super) const ANALYSIS_MEMORY: usize = 64 * 1024 * 1024;
/// A QuickJS analysis has to finish parsing the whole document (and its diff
/// baseline), so its time grows with the input: a fixed two seconds cut
/// large TSX files short.
pub(super) fn analysis_time(bytes: usize) -> Duration {
    Duration::from_secs(bytes.div_ceil(64 * 1024).clamp(2, 30) as u64)
}
