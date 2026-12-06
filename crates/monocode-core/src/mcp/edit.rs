//! Adds one member to a JSONC document by editing its text, so the comments,
//! key order and layout the user wrote stay as they were.
use serde_json::Value;

/// The one member `new` has that `old` lacks, as the keys of the object that
/// holds it, its key and its value. `None` when the change is anything else.
pub(super) fn added_member(old: &Value, new: &Value) -> Option<(Vec<String>, String, Value)> {
    let (old, new) = (old.as_object()?, new.as_object()?);
    if old.keys().any(|key| !new.contains_key(key)) {
        return None;
    }
    let mut added = None;
    for (key, value) in new {
        let change = match old.get(key) {
            None => (Vec::new(), key.clone(), value.clone()),
            Some(previous) if previous != value => {
                let (mut path, member, value) = added_member(previous, value)?;
                path.insert(0, key.clone());
                (path, member, value)
            }
            Some(_) => continue,
        };
        if added.replace(change).is_some() {
            return None;
        }
    }
    added
}

/// `raw` with `"key": value` added to the object at `path`. `None` when the
/// text does not have that shape.
pub(super) fn insert_member(
    raw: &str,
    path: &[String],
    key: &str,
    value: &Value,
) -> Option<String> {
    let target = locate(raw, path)?;
    let name = serde_json::to_string(key).ok()?;
    let mut out = raw.to_owned();
    if !raw[target.open..target.close].contains('\n') {
        let entry = format!("{name}: {}", serde_json::to_string(value).ok()?);
        let text = match (target.members.last(), target.trailing_comma) {
            (None, _) => entry,
            (Some(_), true) => format!(" {entry},"),
            (Some(_), false) => format!(", {entry}"),
        };
        out.insert_str(target.close, &text);
        return Some(out);
    }
    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let indent = match target.members.first() {
        Some(first) => line_indent(raw, first.key_start)?.to_owned(),
        None => format!("{}  ", line_indent(raw, target.close).unwrap_or("")),
    };
    let pretty = serde_json::to_string_pretty(value)
        .ok()?
        .replace('\n', &format!("{newline}{indent}"));
    let comma = if target.trailing_comma { "," } else { "" };
    let entry = format!("{indent}{name}: {pretty}{comma}");
    match line_indent(raw, target.close) {
        Some(close_indent) => {
            out.insert_str(
                target.close - close_indent.len(),
                &format!("{entry}{newline}"),
            );
        }
        None => out.insert_str(target.close, &format!("{newline}{entry}")),
    }
    if let (Some(last), false) = (target.members.last(), target.trailing_comma) {
        out.insert(last.value_end, ',');
    }
    Some(out)
}

/// The blanks before `at` on its line, when nothing else precedes it there.
fn line_indent(raw: &str, at: usize) -> Option<&str> {
    let start = raw[..at].rfind('\n').map_or(0, |newline| newline + 1);
    let indent = &raw[start..at];
    indent
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
        .then_some(indent)
}

struct Member {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

struct Object {
    open: usize,
    close: usize,
    members: Vec<Member>,
    trailing_comma: bool,
}

/// The object at `path`; a key given twice means its last value, as when the
/// document is parsed.
fn locate(raw: &str, path: &[String]) -> Option<Object> {
    let mut scanner = Scanner {
        text: raw.as_bytes(),
        pos: 0,
    };
    scanner.skip_trivia()?;
    let mut object = scanner.object()?;
    for key in path {
        let member = object
            .members
            .iter()
            .rev()
            .find(|member| &member.key == key)?;
        let mut scanner = Scanner {
            text: raw.as_bytes(),
            pos: member.value_start,
        };
        object = scanner.object()?;
    }
    Some(object)
}

struct Scanner<'a> {
    text: &'a [u8],
    pos: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn skip_trivia(&mut self) -> Option<()> {
        loop {
            match (self.peek(), self.text.get(self.pos + 1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.pos += 1,
                (Some(b'/'), Some(b'/')) => {
                    while self.peek().is_some_and(|byte| byte != b'\n') {
                        self.pos += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    let end = self.text[self.pos + 2..]
                        .windows(2)
                        .position(|pair| pair == b"*/")?;
                    self.pos += 2 + end + 2;
                }
                _ => return Some(()),
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        let start = self.pos;
        self.pos += 1;
        loop {
            match self.peek()? {
                b'\\' => self.pos += 2,
                b'"' => break,
                _ => self.pos += 1,
            }
        }
        self.pos += 1;
        serde_json::from_slice(&self.text[start..self.pos]).ok()
    }

    fn object(&mut self) -> Option<Object> {
        if self.peek()? != b'{' {
            return None;
        }
        let open = self.pos;
        self.pos += 1;
        let mut members = Vec::new();
        let mut trailing_comma = false;
        loop {
            self.skip_trivia()?;
            match self.peek()? {
                b'}' => {
                    let close = self.pos;
                    self.pos += 1;
                    return Some(Object {
                        open,
                        close,
                        members,
                        trailing_comma,
                    });
                }
                b'"' if members.is_empty() || trailing_comma => {
                    let key_start = self.pos;
                    let key = self.string()?;
                    self.skip_trivia()?;
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.pos += 1;
                    self.skip_trivia()?;
                    let value_start = self.pos;
                    self.value()?;
                    members.push(Member {
                        key,
                        key_start,
                        value_start,
                        value_end: self.pos,
                    });
                    self.skip_trivia()?;
                    trailing_comma = self.peek()? == b',';
                    if trailing_comma {
                        self.pos += 1;
                    }
                }
                _ => return None,
            }
        }
    }

    fn value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => self.string().map(drop),
            b'{' => self.object().map(drop),
            b'[' => {
                self.pos += 1;
                loop {
                    self.skip_trivia()?;
                    if self.peek()? == b']' {
                        self.pos += 1;
                        return Some(());
                    }
                    self.value()?;
                    self.skip_trivia()?;
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {}
                        _ => return None,
                    }
                }
            }
            _ => {
                let start = self.pos;
                while self.peek().is_some_and(|byte| {
                    !matches!(
                        byte,
                        b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r' | b'/'
                    )
                }) {
                    self.pos += 1;
                }
                (self.pos > start).then_some(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn add(raw: &str, path: &[&str], key: &str, value: Value) -> String {
        let path: Vec<String> = path.iter().map(|key| key.to_string()).collect();
        insert_member(raw, &path, key, &value).unwrap()
    }

    #[test]
    fn adds_under_the_last_member_and_keeps_comments_and_trailing_commas() {
        let raw = "{\n  // servers I use\n  \"mcpServers\": {\n    \"old\": {\"command\": \"node\"}, // keep\n  },\n}\n";
        assert_eq!(
            add(raw, &["mcpServers"], "new", json!({"command": "npx"})),
            "{\n  // servers I use\n  \"mcpServers\": {\n    \"old\": {\"command\": \"node\"}, // keep\n    \"new\": {\n      \"command\": \"npx\"\n    },\n  },\n}\n"
        );
        let raw = "{\n  \"mcp\": {\n    \"a\": 1 // last\n  }\n}";
        assert_eq!(
            add(raw, &["mcp"], "b", json!(2)),
            "{\n  \"mcp\": {\n    \"a\": 1, // last\n    \"b\": 2\n  }\n}"
        );
    }

    #[test]
    fn fills_empty_and_single_line_objects() {
        assert_eq!(add("{}", &[], "a", json!({"b": 1})), r#"{"a": {"b":1}}"#);
        assert_eq!(
            add(r#"{"x": 1}"#, &[], "a", json!(2)),
            r#"{"x": 1, "a": 2}"#
        );
        assert_eq!(add("{\n}", &[], "a", json!(2)), "{\n  \"a\": 2\n}");
    }

    #[test]
    fn follows_the_last_of_duplicate_keys_and_ignores_braces_in_strings_and_comments() {
        let raw = "{\"m\": {\"a\": 1}, /* } */ \"note\": \"{ }\", \"m\": {\"b\": 2}}";
        let out = add(raw, &["m"], "c", json!(3));
        assert_eq!(
            crate::util::jsonc::parse(&out).unwrap()["m"],
            json!({"b": 2, "c": 3})
        );
        assert!(insert_member("{\"m\": [1]}", &["m".into()], "a", &json!(1)).is_none());
    }

    #[test]
    fn finds_only_a_single_added_member() {
        let old = json!({"a": {"b": 1}, "c": 2});
        assert_eq!(
            added_member(&old, &json!({"a": {"b": 1, "d": 3}, "c": 2})),
            Some((vec!["a".into()], "d".into(), json!(3)))
        );
        assert!(added_member(&old, &json!({"a": {"b": 2}, "c": 2})).is_none());
        assert!(added_member(&old, &json!({"a": {"b": 1}})).is_none());
        assert!(added_member(&old, &json!({"a": {"b": 1}, "c": 2, "d": 1, "e": 1})).is_none());
    }
}
