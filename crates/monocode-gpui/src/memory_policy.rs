//! How much memory each cache may keep, in one place. A budget is in bytes
//! unless it says otherwise; a cache that passes it evicts its least recently
//! used entries. Under background pressure `gpu_memory` asks the image caches
//! to give back half their budget.

/// Project logos and other icon-sized artwork, drawn at 24pt or less.
pub(crate) const THUMBNAIL_SIDE: u32 = 128;
pub(crate) const THUMBNAIL_BYTES: usize = 8 << 20;
/// Settings previews a few hundred points across.
pub(crate) const PREVIEW_SIDE: u32 = 1024;
pub(crate) const PREVIEW_BYTES: usize = 24 << 20;
/// Note and inbox images. Wider than any pane, so layouts keep their size.
pub(crate) const CONTENT_SIDE: u32 = 2560;
pub(crate) const CONTENT_BYTES: usize = 96 << 20;

/// Rasterised Mermaid diagrams not on screen.
pub(crate) const MERMAID_BYTES: usize = 32 << 20;
pub(crate) const MERMAID_ITEMS: usize = 32;

/// Decoded attachment images a transcript keeps.
pub(crate) const ATTACHMENT_ITEMS: usize = 32;
pub(crate) const ATTACHMENT_BYTES: usize = 64 << 20;

/// Parsed markdown rows kept per transcript.
pub(crate) const MARKDOWN_ROWS: usize = 128;
pub(crate) const MARKDOWN_BYTES: usize = 2 << 20;

/// Highlighted code fences kept per transcript or Markdown page.
pub(crate) const FENCE_ITEMS: usize = 100;
pub(crate) const FENCE_BYTES: usize = 500_000;

/// Interpreters a transcript keeps for visuals not on screen.
pub(crate) const VISUALS_RETAINED: usize = 8;

/// Conversations that are not on screen keep their history until there are
/// more than this many, or their estimated weight passes the byte budget.
pub(crate) const INACTIVE_HISTORIES: usize = 8;
pub(crate) const INACTIVE_HISTORY_BYTES: usize = 32 << 20;
/// Closed idle conversations kept warm before dropping the entity and its observers.
pub(crate) const INACTIVE_CONVERSATIONS: usize = 8;
/// A history's weight is its source text times this, for the copies the
/// parsed and presented rows hold.
pub(crate) const HISTORY_COPIES: usize = 4;
