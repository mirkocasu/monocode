//! Reading strings out of loosely typed JSON. The variants differ only in what
//! they do with surrounding white space and blank strings.
use serde_json::Value;

/// The string in `value`, trimmed, unless it is blank.
pub fn as_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// The string at `key`, trimmed, unless it is blank.
pub fn text_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(as_text)
}

/// The first of `keys` holding a string that is not blank, trimmed.
pub fn first_text(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| text_field(value, key))
}

/// The string at `key`, trimmed, even when that leaves it empty.
pub fn trimmed_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_skips_blank_strings_and_trimmed_field_keeps_them() {
        let value = json!({"blank": "  ", "name": " Ada ", "count": 3});
        assert_eq!(text_field(&value, "name").as_deref(), Some("Ada"));
        assert_eq!(text_field(&value, "blank"), None);
        assert_eq!(text_field(&value, "count"), None);
        assert_eq!(trimmed_field(&value, "blank").as_deref(), Some(""));
        assert_eq!(
            first_text(&value, &["missing", "blank", "name"]).as_deref(),
            Some("Ada")
        );
        assert_eq!(text_field(&json!("not an object"), "name"), None);
    }
}
