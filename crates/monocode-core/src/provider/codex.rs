//! Codex `app-server` JSON-RPC.
use super::*;

pub(super) fn initialize_params() -> Value {
    json!({"clientInfo":{"name":"monocode_native","title":"MonoCode Native","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}})
}

pub(super) fn initialized() -> Value {
    json!({"method":"initialized"})
}

/// Codex asks for the client's clock at any time, even before `thread/start`
/// has replied. Answers `v` when it is that request.
pub(super) fn answer_clock(v: &Value, stdin: &mut impl Write) -> Result<bool, String> {
    if v["method"] != "currentTime/read" || v.get("id").is_none() {
        return Ok(false);
    }
    write_json(
        stdin,
        json!({"id":v["id"],"result":{"currentTimeAt":crate::time::now_ms()/1000}}),
    )?;
    Ok(true)
}
