//! Provider patches use the same virtualized native review as local changes.
use crate::diff_view::{DiffFile, DiffNotice};
use gpui::SharedString;
use monocode_core::{
    diff::{Block, Line, LineKind, Text},
    inbox::Diff,
};
use std::sync::Arc;

/// The paths a patch section names: its `+++` and `---` lines (a deleted file
/// has only the old one) and, for binary files that have neither, the
/// `diff --git` header it begins with.
fn section_paths(section: &str) -> Vec<String> {
    let unquote = |path: &str| {
        let path = serde_json::from_str::<String>(path).unwrap_or_else(|_| path.to_string());
        path.strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(&path)
            .to_string()
    };
    let mut paths: Vec<String> = ["+++ ", "--- "]
        .into_iter()
        .filter_map(|marker| {
            section
                .lines()
                .find_map(|line| line.strip_prefix(marker))
                .filter(|path| *path != "/dev/null")
                .map(unquote)
        })
        .collect();
    if let Some(header) = section.lines().next()
        && let Some((_, new)) = header.rsplit_once(" b/")
    {
        paths.push(new.to_string());
    }
    paths
}
fn hunk_start(value: &str) -> u32 {
    value
        .trim_start_matches(['+', '-'])
        .split(',')
        .next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}
/// The lines are ranges of one copy of the section.
fn blocks(section: &str) -> Vec<Block> {
    let section: Arc<str> = section.into();
    let (mut old, mut new) = (0, 0);
    let mut lines = vec![];
    let mut in_hunk = false;
    for raw in section.lines() {
        if raw.starts_with("@@ ") {
            let mut parts = raw.split_whitespace().skip(1);
            old = hunk_start(parts.next().unwrap_or("-1"));
            new = hunk_start(parts.next().unwrap_or("+1"));
            in_hunk = true;
            lines.push(Line {
                kind: LineKind::Hunk,
                text: Text::within(&section, raw),
                old_number: None,
                new_number: None,
                chunk: None,
            });
            continue;
        }
        if !in_hunk {
            continue;
        }
        let (kind, old_number, new_number) = match raw.as_bytes().first() {
            Some(b'+') => {
                let n = new;
                new += 1;
                (LineKind::Add, None, Some(n))
            }
            Some(b'-') => {
                let n = old;
                old += 1;
                (LineKind::Del, Some(n), None)
            }
            Some(b' ') => {
                let (o, n) = (old, new);
                old += 1;
                new += 1;
                (LineKind::Context, Some(o), Some(n))
            }
            _ => continue,
        };
        lines.push(Line {
            kind,
            text: Text::within(&section, &raw[1..]),
            old_number,
            new_number,
            chunk: None,
        });
    }
    if lines.is_empty() {
        vec![]
    } else {
        vec![Block::Hunk { lines, chunk: None }]
    }
}
pub(super) fn models(diff: &Diff) -> Vec<DiffFile> {
    let sections = diff.patch.split("diff --git ").skip(1).collect::<Vec<_>>();
    diff.files
        .iter()
        .map(|file| {
            let section = sections
                .iter()
                .find(|section| section_paths(section).contains(&file.path))
                .copied()
                .unwrap_or("");
            let binary = section.contains("Binary files ") || section.contains("GIT binary patch");
            DiffFile {
                id: SharedString::from(format!("inbox-diff-{}", file.path)),
                path: file.path.clone(),
                label: file.path.clone(),
                binary,
                too_large: diff.truncated && section.is_empty(),
                empty_message: if section.is_empty() && !diff.truncated {
                    Some(DiffNotice::NoTextualDiff)
                } else {
                    None
                },
                additions: file.additions.max(0).min(u32::MAX as i64) as u32,
                deletions: file.deletions.max(0).min(u32::MAX as i64) as u32,
                blocks: Arc::new(blocks(section)),
                can_stage: false,
                can_discard: false,
                can_stage_hunk: false,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::inbox::DiffFile as ProviderFile;

    fn file(path: &str) -> ProviderFile {
        ProviderFile {
            path: path.into(),
            additions: 0,
            deletions: 2,
        }
    }

    #[test]
    fn sections_follow_their_paths_never_their_position() {
        let diff = Diff {
            files: vec![file("big.rs"), file("gone.rs"), file("logo.png")],
            patch: "diff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n--- a/gone.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n\
                    diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n"
                .into(),
            ..Default::default()
        };
        let models = models(&diff);
        assert!(
            models[0].blocks.is_empty() && models[0].empty_message.is_some(),
            "a file with no section must not borrow the first one"
        );
        let Block::Hunk { lines, .. } = &models[1].blocks[0] else {
            panic!("the deleted file keeps its own hunk")
        };
        assert_eq!(lines.len(), 3);
        assert!(!models[1].binary);
        assert!(models[2].binary && models[2].blocks.is_empty());
    }

    #[test]
    fn hunk_lines_are_numbered_from_each_hunk_header() {
        let diff = Diff {
            files: vec![file("a.rs")],
            patch: "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
                    @@ -3,3 +3,3 @@ fn main\n keep\n-old\n+new\n tail\n\\ No newline at end of file\n\
                    @@ -20,2 +20,3 @@\n ctx\n+added\n ctx2\n"
                .into(),
            ..Default::default()
        };
        let models = models(&diff);
        let Block::Hunk { lines, .. } = &models[0].blocks[0] else {
            panic!("one hunk block")
        };
        let numbers = lines
            .iter()
            .map(|line| (line.kind, line.old_number, line.new_number))
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            [
                (LineKind::Hunk, None, None),
                (LineKind::Context, Some(3), Some(3)),
                (LineKind::Del, Some(4), None),
                (LineKind::Add, None, Some(4)),
                (LineKind::Context, Some(5), Some(5)),
                (LineKind::Hunk, None, None),
                (LineKind::Context, Some(20), Some(20)),
                (LineKind::Add, None, Some(21)),
                (LineKind::Context, Some(21), Some(22)),
            ],
            "numbering restarts at each header and skips the no-newline marker"
        );
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "@@ -3,3 +3,3 @@ fn main",
                "keep",
                "old",
                "new",
                "tail",
                "@@ -20,2 +20,3 @@",
                "ctx",
                "added",
                "ctx2"
            ]
        );
        let (first, last) = (&lines[0].text, &lines[8].text);
        let span = (last.as_ptr() as usize + last.len()).wrapping_sub(first.as_ptr() as usize);
        assert_eq!(
            span,
            diff.patch.find("ctx2").unwrap() + 4 - diff.patch.find("@@ -3").unwrap(),
            "the lines are ranges of one copy of the section, not one allocation each"
        );
    }

    #[test]
    fn a_truncated_patch_marks_the_files_it_dropped_as_too_large() {
        let diff = Diff {
            files: vec![file("kept.rs"), file("dropped.rs")],
            patch: "diff --git a/kept.rs b/kept.rs\n--- a/kept.rs\n+++ b/kept.rs\n@@ -1 +1 @@\n-a\n+b\n"
                .into(),
            truncated: true,
            ..Default::default()
        };
        let models = models(&diff);
        assert!(!models[0].too_large && !models[0].blocks.is_empty());
        assert!(models[1].too_large && models[1].empty_message.is_none());
    }
}
