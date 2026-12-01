use monocode_core::{
    tool::{ToolAction, ToolState},
    transcript::{
        Role, Row,
        git_report::{self, Report, Run},
        tool_calls,
    },
};

/// The shell commands of `rows`' tool calls, with output and success.
pub(crate) fn runs(rows: &[Row]) -> Vec<(String, String, bool)> {
    tool_calls(rows)
        .filter_map(|(_, tool)| {
            let shown = tool.presentation();
            if shown.action != ToolAction::Run && shown.command.is_none() {
                return None;
            }
            let command = shown.command.unwrap_or(shown.target);
            Some((
                command,
                tool.output.into_string(),
                tool.state == ToolState::Completed,
            ))
        })
        .collect()
}

pub(crate) fn report_of(runs: &[(String, String, bool)]) -> Report {
    let runs: Vec<_> = runs
        .iter()
        .map(|(command, output, ok)| Run {
            command,
            output,
            ok: *ok,
        })
        .collect();
    git_report::report(&runs)
}

/// The hash of the most recent commit in `rows`, from any turn.
fn latest_commit(rows: &[Row]) -> Option<String> {
    rows.iter()
        .rev()
        .filter(|row| row.role == Role::Tool && row.text.contains("commit"))
        .find_map(|row| {
            report_of(&runs(std::slice::from_ref(row)))
                .commits
                .pop()
                .map(|commit| commit.hash)
        })
}

/// What reading the rows that changed found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkRead {
    /// Files the changed rows' successful edit tools named.
    pub paths: Vec<String>,
    /// The latest commit when the read could settle it: `Some(None)` after
    /// reading every row and finding none, `None` when only newer rows were
    /// read and held no commit.
    pub commit: Option<Option<String>>,
}

/// Which rows of a transcript changed since its tool calls were last read for
/// the files they edited and the commits they made, so a refresh parses the
/// rows of the latest turn rather than the whole history.
#[derive(Default)]
pub(crate) struct WorkEvidence {
    /// The first row, by source index, that changed since the last read.
    changed_from: Option<usize>,
}

impl WorkEvidence {
    /// The source changed from row `at` on.
    pub(crate) fn changed(&mut self, at: usize) {
        self.changed_from = Some(self.changed_from.map_or(at, |from| from.min(at)));
    }

    /// Rows were put above the source's first `shift`, renumbering it.
    pub(crate) fn shifted(&mut self, shift: usize) {
        self.changed_from = self.changed_from.map(|from| from + shift);
    }

    /// Reads what changed in the part of `source` from `window` on, where
    /// the store's rows begin.
    pub(crate) fn read(&mut self, source: &[Row], window: usize) -> WorkRead {
        let Some(from) = self.changed_from.take() else {
            return WorkRead::default();
        };
        let from = from.min(source.len());
        // A message's rows are read together, from the one that starts it.
        let from = source[..(from + 1).min(source.len())]
            .iter()
            .rposition(|row| row.first)
            .unwrap_or(0)
            .max(window)
            .min(source.len());
        let changed = &source[from..];
        let whole = from == window;
        let commit = latest_commit(changed);
        WorkRead {
            paths: monocode_core::transcript::edited_paths(changed),
            commit: if whole {
                Some(commit)
            } else {
                commit.map(Some)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::tool::ToolCall;

    fn tool(id: &str, name: &str, input: serde_json::Value, output: &str) -> Row {
        let mut call = ToolCall::new(id, name);
        call.input = input.to_string();
        call.output = output.into();
        call.state = ToolState::Completed;
        Row {
            role: Role::Tool,
            text: serde_json::to_string(&call).unwrap(),
            first: true,
            sent_at: None,
            action: None,
        }
    }
    fn edit(path: &str) -> Row {
        tool("e", "Edit", serde_json::json!({"file_path": path}), "")
    }
    fn commit(hash: &str) -> Row {
        tool(
            "c",
            "Bash",
            serde_json::json!({"command": "git commit -m x"}),
            &format!("[main {hash}] x\n 1 file changed"),
        )
    }
    fn user(text: &str) -> Row {
        Row {
            role: Role::User,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[test]
    fn only_the_rows_changed_since_the_last_read_are_read_again() {
        let mut source = vec![user("one"), edit("/p/a.rs"), commit("aaaaaaa"), user("two")];
        let mut evidence = WorkEvidence::default();
        assert_eq!(evidence.read(&source, 0), WorkRead::default());

        evidence.changed(0);
        let first = evidence.read(&source, 0);
        assert_eq!(first.paths, ["/p/a.rs"]);
        assert_eq!(first.commit, Some(Some("aaaaaaa".into())));
        assert_eq!(evidence.read(&source, 0), WorkRead::default());

        source.push(edit("/p/b.rs"));
        evidence.changed(4);
        // Poison the rows already read: reading them again would show.
        source[1] = user("not an edit any more");
        source[2] = user("not a commit any more");
        let next = evidence.read(&source, 0);
        assert_eq!(next.paths, ["/p/b.rs"]);
        assert_eq!(next.commit, None, "a commit already known stays the latest");

        source.push(commit("bbbbbbb"));
        evidence.changed(5);
        assert_eq!(
            evidence.read(&source, 0).commit,
            Some(Some("bbbbbbb".into()))
        );
    }

    #[test]
    fn a_changed_message_is_read_from_its_first_row_and_older_pages_are_not() {
        let tail = Row {
            first: false,
            ..user("")
        };
        let source = vec![user("older page"), edit("/p/old.rs"), edit("/p/a.rs"), tail];
        let mut evidence = WorkEvidence::default();
        evidence.changed(3);
        assert_eq!(evidence.read(&source, 2).paths, ["/p/a.rs"]);
        evidence.changed(0);
        assert_eq!(
            evidence.read(&source, 2).paths,
            ["/p/a.rs"],
            "the page above the store's window is never read"
        );
    }

    #[test]
    fn reading_every_row_can_find_there_is_no_commit_left() {
        let source = vec![user("one"), edit("/p/a.rs")];
        let mut evidence = WorkEvidence::default();
        evidence.changed(0);
        assert_eq!(evidence.read(&source, 0).commit, Some(None));
    }
}
