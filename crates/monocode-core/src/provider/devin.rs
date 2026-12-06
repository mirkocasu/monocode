//! Supervised Devin sessions. Devin's ACP server has no mode that asks before
//! workspace edits, but its permission rules can: the child runs with a copy of
//! the user's config whose `ask` list also covers every write. `--config`
//! replaces the user config rather than layering on it, so the copy keeps the
//! user's own settings.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};

pub(crate) const ASK_EDITS_RULE: &str = "Write(**)";

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Where the supervised config copies live: the selected database's folder.
pub(crate) fn set_data_dir(dir: PathBuf) {
    let _ = DATA_DIR.set(dir);
}

fn config_dir(data_dir: Option<&Path>) -> Result<PathBuf, String> {
    data_dir
        .map(|dir| dir.join("devin"))
        .ok_or_else(|| "No data directory for Devin's supervised config".into())
}

/// The `--config` arguments for a supervised `devin acp` child.
pub(super) fn supervised_args() -> Result<Vec<String>, String> {
    let config = ask_before_edits(read_user_config()?.as_deref())?;
    let dir = config_dir(DATA_DIR.get().map(PathBuf::as_path))?;
    let path = write_once(&dir, &config)?;
    Ok(vec!["--config".into(), path.to_string_lossy().into_owned()])
}

pub(super) fn api_key() -> Option<String> {
    let home = crate::util::env::home()?;
    let mut candidates = Vec::new();
    for key in ["APPDATA", "XDG_DATA_HOME", "XDG_CONFIG_HOME"] {
        if let Some(dir) = std::env::var_os(key) {
            candidates.push(PathBuf::from(dir).join("devin/credentials.toml"));
        }
    }
    for path in [
        "AppData/Roaming/devin/credentials.toml",
        ".local/share/devin/credentials.toml",
        ".config/devin/credentials.toml",
    ] {
        candidates.push(home.join(path));
    }
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(path) {
            for key in ["windsurf_api_key", "devin_api_key", "api_key"] {
                for line in text.lines() {
                    if let Some((name, value)) = line.split_once('=') {
                        if name.trim() == key {
                            let value = value.trim();
                            if let Some(quote) =
                                value.chars().next().filter(|ch| *ch == '\"' || *ch == '\'')
                            {
                                if let Some(end) = value[1..].find(quote) {
                                    let value = &value[1..end + 1];
                                    if !value.trim().is_empty() {
                                        return Some(value.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// The user config file Devin itself reads.
fn user_config_path() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    } else {
        crate::util::env::xdg_config_home()
    }?;
    Some(dir.join("devin").join("config.json"))
}

fn read_user_config() -> Result<Option<String>, String> {
    let Some(path) = user_config_path() else {
        return Ok(None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

/// The user's config with an `ask` rule for every write. Anything it cannot
/// extend safely is an error: Supervised must not start without the rule.
pub(crate) fn ask_before_edits(user: Option<&str>) -> Result<String, String> {
    const HELP: &str = "Supervised mode needs it to make Devin ask before edits.";
    let mut config = match user.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => {
            let cleaned = crate::util::jsonc::strip(text).ok_or_else(|| {
                format!("Devin's config.json has an unterminated comment. {HELP}")
            })?;
            serde_json::from_str::<Value>(&cleaned)
                .map_err(|e| format!("Devin's config.json is not valid JSON ({e}). {HELP}"))?
        }
        None => json!({}),
    };
    let ask = config
        .as_object_mut()
        .ok_or_else(|| format!("Devin's config.json is not a JSON object. {HELP}"))?
        .entry("permissions")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("Devin's config.json `permissions` is not an object. {HELP}"))?
        .entry("ask")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| format!("Devin's config.json `permissions.ask` is not a list. {HELP}"))?;
    if !ask.iter().any(|rule| rule.as_str() == Some(ASK_EDITS_RULE)) {
        ask.push(json!(ASK_EDITS_RULE));
    }
    serde_json::to_string_pretty(&config).map_err(|e| e.to_string())
}

/// Named by content so a running child's file is never rewritten in place.
fn write_once(dir: &Path, contents: &str) -> Result<PathBuf, String> {
    let mut hasher = DefaultHasher::new();
    contents.hash(&mut hasher);
    let path = dir.join(format!("supervised-{:016x}.json", hasher.finish()));
    if path.is_file() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // The copy can hold whatever the user keeps in config.json: owner-only.
    if let Err(error) = crate::util::fsx::write_private(&path, contents.as_bytes()) {
        // Another spawn wrote the same content first.
        if !path.is_file() {
            return Err(format!("{}: {error}", path.display()));
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask_rules(config: &str) -> Vec<String> {
        let value: Value = serde_json::from_str(config).unwrap();
        value["permissions"]["ask"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_supervised_config_lives_under_the_selected_data_dir() {
        assert_eq!(
            config_dir(Some(Path::new("/data/com.monocode.desktop"))).unwrap(),
            Path::new("/data/com.monocode.desktop/devin")
        );
        assert!(config_dir(None).is_err());
    }

    #[test]
    fn adds_the_write_rule_and_keeps_the_users_settings() {
        let merged = ask_before_edits(Some(
            r#"{"theme_mode":"dark","permissions":{"allow":["Exec(python3)"],"ask":["exec"]}}"#,
        ))
        .unwrap();
        let value: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(value["theme_mode"], "dark");
        assert_eq!(value["permissions"]["allow"], json!(["Exec(python3)"]));
        assert_eq!(ask_rules(&merged), vec!["exec", ASK_EDITS_RULE]);
        // Idempotent: the rule is not added twice.
        assert_eq!(
            ask_rules(&ask_before_edits(Some(&merged)).unwrap()),
            vec!["exec", ASK_EDITS_RULE]
        );
    }

    #[test]
    fn starts_from_an_empty_config() {
        assert_eq!(
            ask_rules(&ask_before_edits(None).unwrap()),
            vec![ASK_EDITS_RULE]
        );
        assert_eq!(
            ask_rules(&ask_before_edits(Some("  ")).unwrap()),
            vec![ASK_EDITS_RULE]
        );
    }

    #[test]
    fn refuses_configs_it_cannot_extend() {
        assert!(ask_before_edits(Some("{} /* unterminated")).is_err());
        assert!(ask_before_edits(Some("[]")).is_err());
        assert!(ask_before_edits(Some(r#"{"permissions":[]}"#)).is_err());
        assert!(ask_before_edits(Some(r#"{"permissions":{"ask":"Write(**)"}}"#)).is_err());
    }

    #[test]
    fn preserves_settings_and_permissions_in_commented_configs() {
        let user = r#"{
            // User-wide model and proxy settings.
            "agent": { "model": "swe-2-high" },
            "proxy": { "url": "https://example.invalid/a//b/*literal*/" },
            "label": "雪 \" // still a string /* not a comment */",
            "permissions": {
                "allow": ["Exec(git status)"], /* Keep existing grants. */
                "deny": ["Write(.env*)"],
                "ask": ["exec"]
            }
        } // A trailing comment is also valid."#;
        let merged = ask_before_edits(Some(user)).unwrap();
        let value: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(value["agent"]["model"], "swe-2-high");
        assert_eq!(
            value["proxy"]["url"],
            "https://example.invalid/a//b/*literal*/"
        );
        assert_eq!(
            value["label"],
            "雪 \" // still a string /* not a comment */"
        );
        assert_eq!(value["permissions"]["allow"], json!(["Exec(git status)"]));
        assert_eq!(value["permissions"]["deny"], json!(["Write(.env*)"]));
        assert_eq!(ask_rules(&merged), vec!["exec", ASK_EDITS_RULE]);
        assert_eq!(
            ask_rules(&ask_before_edits(Some("{ // comment\r\n}")).unwrap()),
            vec![ASK_EDITS_RULE]
        );
    }

    #[test]
    fn malformed_commented_configs_still_fail_closed() {
        for user in [
            "{} /* unterminated",
            r#"{"a": 1/* a comment cannot join number tokens */2}"#,
            r#"{"permissions": {"ask": /* still the wrong type */ "Write(**)"}}"#,
            r#"{"permissions": [/* still the wrong type */]}"#,
            r#"{"a": "unterminated // comment"#,
        ] {
            assert!(ask_before_edits(Some(user)).is_err(), "Accepted {user}");
        }
    }

    #[test]
    fn writes_each_config_once_by_content() {
        let dir =
            std::env::temp_dir().join(format!("monocode-devin-config-{}", std::process::id()));
        let first = write_once(&dir, "{}").unwrap();
        assert_eq!(write_once(&dir, "{}").unwrap(), first);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{}");
        assert_ne!(write_once(&dir, "{\"a\":1}").unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
