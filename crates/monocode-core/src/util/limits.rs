//! Size limits that more than one module enforces. The `HOST_*` values mirror
//! MonoCode Host (host/*.ts), which refuses anything larger; change both sides
//! together.

/// src-tauri fs.rs `MAX_TEXT_FILE_BYTES`: larger files show as too large to
/// diff, checkpoint or send to the phone.
pub const MAX_TEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// host/workspace-commands.ts `MAX_TEXT_FILE`.
pub const HOST_TEXT_FILE_BYTES: usize = 1024 * 1024;
/// host/workspace-commands.ts `MAX_PREVIEW_FILE`.
pub const HOST_PREVIEW_FILE_BYTES: usize = 10 * 1024 * 1024;
/// host/attachments.ts `MAX_REMOTE_ATTACHMENT_BYTES`.
pub const HOST_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// host/attachments.ts `MAX_CHUNK_BYTES`.
pub const HOST_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
