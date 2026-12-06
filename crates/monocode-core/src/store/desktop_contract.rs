//! Rules the desktop app applies when it writes an indexed Mono's blocks.
//! Native writes the same tables, so a block saved here must page, search and
//! count as a draft exactly as one saved there. The desktop's tables are kept
//! as fixtures under store/fixtures.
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

    /// The desktop's tables for an indexed Mono, created in a native fixture.
    pub(in crate::store) fn create_mono_tables(conn: &Connection) {
        conn.execute_batch(include_str!("fixtures/desktop_mono_tables.sql"))
            .unwrap();
    }

    /// The first desktop schema, for databases that predate the native app.
    pub(in crate::store) fn original_desktop_schema() -> &'static str {
        include_str!("fixtures/desktop_v1_schema.sql")
    }

    #[test]
    fn search_text_joins_every_indexed_field_in_order_and_lowercases() {
        let block = json!({
            "role": "tool",
            "text": "Ran",
            "tool": {
                "title": "Shell",
                "detail": "Detail",
                "preview": {"query": "Q", "path": "P", "output": "Out", "title": "T"},
            },
            "image": {"name": "Name", "alt": "Alt"},
        });
        assert_eq!(
            search_text(&block),
            "ran\nshell\nname\nalt\ndetail\nq\np\nout\nt"
        );
        assert_eq!(search_text(&json!({"role":"user","text":"Hi"})), "hi");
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
}
