//! Size limits that more than one module enforces. The `HOST_*` values mirror
//! MonoCode Host (host/*.ts), which refuses anything larger; change both sides
//! together.

/// Larger files show as too large to diff, checkpoint or send to the phone.
pub const MAX_TEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// The largest text file the host reads.
pub const HOST_TEXT_FILE_BYTES: usize = 1024 * 1024;
/// The largest file the host previews.
pub const HOST_PREVIEW_FILE_BYTES: usize = 10 * 1024 * 1024;
/// The largest attachment the host accepts.
pub const HOST_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// The largest chunk of an attachment the host accepts.
pub const HOST_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
