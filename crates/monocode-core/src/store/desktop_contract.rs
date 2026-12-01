//! Rules the desktop app (src-tauri/src/mono_transcript.rs) applies when it
//! writes an indexed Mono's blocks. Native writes the same tables, so a block
//! saved here must page, search and count as a draft exactly as one saved there.
//! The tests read the desktop source and fail when either side drifts.
use serde_json::Value;

/// Roles whose block text the desktop indexes for search.
const SEARCH_ROLES: [&str; 6] = ["user", "assistant", "tool", "tasks", "plan", "image"];
/// Block fields the desktop indexes, in its order.
const SEARCH_FIELDS: [&[&str]; 9] = [
    &["text"],
    &["tool", "title"],
    &["image", "name"],
    &["image", "alt"],
    &["tool", "detail"],
    &["tool", "preview", "query"],
    &["tool", "preview", "path"],
    &["tool", "preview", "output"],
    &["tool", "preview", "title"],
];
/// Roles that open a turn when they are not internal.
const TURN_ROLES: [&str; 2] = ["user", "handoff"];

pub(super) fn search_text(block: &Value) -> String {
    let role = block["role"].as_str().unwrap_or("");
    if !SEARCH_ROLES.contains(&role) {
        return String::new();
    }
    SEARCH_FIELDS
        .iter()
        .filter_map(|path| path.iter().fold(block, |value, key| &value[key]).as_str())
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase()
}

/// Whether a block starts a turn. A window's first block always does: the
/// window itself begins at a turn. The block after a handoff starts one too.
pub(super) fn starts_turn(block: &Value, first: bool, after_handoff: bool) -> bool {
    first
        || after_handoff
        || (block["internal"] != true && TURN_ROLES.contains(&block["role"].as_str().unwrap_or("")))
        || block.get("monoHabit").is_some()
}

pub(super) fn is_user(block: &Value) -> bool {
    block["role"] == "user"
}

pub(super) fn is_draft(block: &Value) -> bool {
    is_user(block) && block["draft"] == true
}

#[cfg(test)]
pub(in crate::store) mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;

    const MONO_TRANSCRIPT: &str = include_str!("../../../../src-tauri/src/mono_transcript.rs");
    const SESSION_STORE: &str = include_str!("../../../../src-tauri/src/session_store.rs");

    /// The text between two markers of a desktop source file.
    fn between<'a>(source: &'a str, from: &str, to: &str) -> &'a str {
        let rest = source
            .split(from)
            .nth(1)
            .unwrap_or_else(|| panic!("desktop source no longer has {from:?}"));
        rest.split(to).next().unwrap()
    }

    /// The desktop's tables for an indexed Mono, created in a native fixture.
    pub(in crate::store) fn create_mono_tables(conn: &Connection) {
        let tables = between(MONO_TRANSCRIPT, "pub(crate) fn ensure_tables", "\",\n");
        let sql = tables.split_once("\"").unwrap().1;
        conn.execute_batch(sql).unwrap();
    }

    /// The first desktop schema, for databases that predate the native app.
    pub(in crate::store) fn original_desktop_schema() -> &'static str {
        between(SESSION_STORE, "const MIGRATION_V1: &str = r#\"", "\"#;")
    }

    fn quoted(text: &str) -> Vec<&str> {
        text.split('"').skip(1).step_by(2).collect()
    }

    #[test]
    fn search_roles_and_fields_match_the_desktop_index() {
        let function = between(MONO_TRANSCRIPT, "fn search_text(", ".to_lowercase()");
        let roles = between(function, "Some(", ")\n    ) {");
        assert_eq!(quoted(roles), SEARCH_ROLES);
        let fields: Vec<Vec<&str>> = function
            .lines()
            .filter(|line| line.contains("].as_str()"))
            .map(|line| quoted(line.trim()))
            .filter(|path| path[0] != "role")
            .collect();
        let ours: Vec<Vec<&str>> = SEARCH_FIELDS.iter().map(|path| path.to_vec()).collect();
        assert_eq!(fields, ours);
    }

    #[test]
    fn turn_roles_and_draft_rule_match_the_desktop_writer() {
        let writer = between(MONO_TRANSCRIPT, "fn insert_blocks(", "fn search_text(");
        let roles = between(writer, "matches!(role, ", ")");
        assert_eq!(quoted(roles), TURN_ROLES);
        assert!(writer.contains("block.get(\"monoHabit\").is_some()"));
        assert!(writer.contains("user && block[\"draft\"].as_bool().unwrap_or(false)"));
        assert!(writer.contains("after_handoff = role == \"handoff\""));
    }

    #[test]
    fn only_conversation_roles_are_searchable_and_previews_are_indexed() {
        let tool = json!({"role":"tool","text":"Ran","tool":{"title":"Shell","preview":{"title":"cargo test"}}});
        assert_eq!(search_text(&tool), "ran\nshell\ncargo test");
        for role in ["handoff", "reasoning", "error", "notice"] {
            assert_eq!(search_text(&json!({"role":role,"text":"Hidden"})), "");
        }
    }

    #[test]
    fn a_handoff_opens_its_own_turn_unless_it_is_internal() {
        let handoff = json!({"role":"handoff"});
        let internal = json!({"role":"handoff","internal":true});
        let reply = json!({"role":"assistant"});
        assert!(starts_turn(&handoff, false, false));
        assert!(!starts_turn(&internal, false, false));
        assert!(starts_turn(&reply, false, true));
        assert!(!starts_turn(&reply, false, false));
        assert!(!starts_turn(
            &json!({"role":"user","internal":true}),
            false,
            false
        ));
        assert!(starts_turn(&reply, true, false));
        assert!(starts_turn(
            &json!({"role":"assistant","monoHabit":{}}),
            false,
            false
        ));
    }

    #[test]
    fn only_user_drafts_are_drafts() {
        assert!(is_draft(&json!({"role":"user","draft":true})));
        assert!(!is_draft(&json!({"role":"assistant","draft":true})));
        assert!(!is_draft(&json!({"role":"user"})));
    }

    #[test]
    fn every_column_of_the_native_schema_copy_is_one_the_desktop_defines() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("shared_schema.sql"))
            .unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('sessions')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.len() > 20);
        for column in columns {
            assert!(
                SESSION_STORE.contains(&column),
                "the desktop schema no longer mentions sessions.{column}"
            );
        }
    }
}
