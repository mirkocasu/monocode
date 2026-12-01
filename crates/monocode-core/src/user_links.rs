//! The first web link in a user message, following sessions/model/linkPreview.ts.
use std::{ops::Range, sync::LazyLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserLink {
    /// The parsed, normalized address (`URL.href`).
    pub url: String,
    /// Lowercase host without `www.`.
    pub host: String,
    pub display_url: String,
    pub github_work_item: Option<GithubWorkItemLink>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubWorkItemLink {
    /// "pr" or "issue".
    pub kind: &'static str,
    pub repo: String,
    pub number: u64,
}

/// parseUserMessageLink: the link, and the bytes of `text` it replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserMessageLink {
    pub link: UserLink,
    pub range: Range<usize>,
}

/// Find the first web URL and preserve the rest of the user's message.
pub fn parse_user_message_link(text: &str) -> Option<UserMessageLink> {
    static URL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"(?i)https?://[^\s<>"']+"#).unwrap());
    let found = URL.find(text)?;
    let value = trim_url_punctuation(found.as_str());
    let link = parse_http_url(value)?;
    Some(UserMessageLink {
        link,
        range: found.start()..found.start() + value.len(),
    })
}

/// The first link of a message stored as `chunks`, and the chunk that holds
/// it. A link that crosses a chunk boundary moves to the start of its own
/// chunk, so it is found whole; the chunks still join to the same text.
pub fn link_in_chunks(chunks: &mut Vec<String>) -> Option<(usize, UserMessageLink)> {
    let mut found = parse_user_message_link(&chunks.concat())?;
    let (mut chunk, mut start) = (0, 0);
    while start + chunks[chunk].len() <= found.range.start {
        start += chunks[chunk].len();
        chunk += 1;
    }
    let mut covered = start + chunks[chunk].len();
    if found.range.end > covered {
        let offset = found.range.start - start;
        let mut link = chunks[chunk].split_off(offset);
        let mut next = chunk + 1;
        while covered < found.range.end {
            covered += chunks[next].len();
            link.push_str(&chunks[next]);
            next += 1;
        }
        chunks.splice(chunk + 1..next, [link]);
        if chunks[chunk].is_empty() {
            chunks.remove(chunk);
        } else {
            chunk += 1;
        }
        start = found.range.start;
    }
    found.range = found.range.start - start..found.range.end - start;
    Some((chunk, found))
}

fn parse_http_url(value: &str) -> Option<UserLink> {
    let parsed = url::Url::parse(value).ok()?;
    if !matches!(parsed.scheme(), "https" | "http")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let display_host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let path = if parsed.path() == "/" {
        ""
    } else {
        parsed.path()
    };
    let search = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
    let hash = parsed
        .fragment()
        .map(|f| format!("#{f}"))
        .unwrap_or_default();
    Some(UserLink {
        url: parsed.as_str().to_owned(),
        display_url: format!("{display_host}{path}{search}{hash}"),
        github_work_item: github_work_item(&parsed, &display_host),
        host: display_host,
    })
}

fn github_work_item(url: &url::Url, display_host: &str) -> Option<GithubWorkItemLink> {
    if display_host != "github.com" {
        return None;
    }
    github_work_item_path(url.path().trim_start_matches('/'))
}

/// The one rule for a GitHub issue or pull request path, `owner/repo/pull/12`,
/// wherever a link names one: a number without leading zeros that JavaScript
/// can hold, ending at a word boundary, in a repository GitHub could name.
pub(crate) fn github_work_item_path(path: &str) -> Option<GithubWorkItemLink> {
    let mut parts = path.splitn(4, '/');
    let (owner, name, kind, rest) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let kind = match kind.to_ascii_lowercase().as_str() {
        "pull" => "pr",
        "issues" => "issue",
        _ => return None,
    };
    let digits = &rest[..rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len())];
    if digits.starts_with('0')
        || rest[digits.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        || !is_github_name(owner)
        || !is_github_name(name)
    {
        return None;
    }
    // Number.isSafeInteger.
    let number = digits.parse::<u64>().ok().filter(|&n| n < 1 << 53)?;
    Some(GithubWorkItemLink {
        kind,
        repo: format!("{owner}/{name}"),
        number,
    })
}

/// An owner or repository name as GitHub allows it.
pub(crate) fn is_github_name(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn trim_url_punctuation(value: &str) -> &str {
    let mut value = value.trim_end_matches(['.', ',', '!', ';', ':']);
    for (opening, closing) in [('(', ')'), ('[', ']'), ('{', '}')] {
        while value.ends_with(closing)
            && value.matches(closing).count() > value.matches(opening).count()
        {
            value = &value[..value.len() - 1];
        }
    }
    value
}

/// UserLinkPreview's plainTextSummary: a GitHub body as one run of prose.
pub fn plain_text_summary(value: &str) -> String {
    static STEPS: LazyLock<[(regex::Regex, &str); 5]> = LazyLock::new(|| {
        [
            (r"!\[[^\]]*\]\([^)]*\)", ""),
            (r"\[([^\]]+)\]\([^)]*\)", "$1"),
            (r"<[^>]+>", " "),
            (r"[`*_>#~|-]+", " "),
            (r"\s+", " "),
        ]
        .map(|(re, with)| (regex::Regex::new(re).unwrap(), with))
    });
    let mut text = value.to_owned();
    for (re, with) in STEPS.iter() {
        text = re.replace_all(&text, *with).into_owned();
    }
    text.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(text: &str) -> Vec<String> {
        let mut transcript = crate::transcript::Transcript::default();
        transcript.begin(crate::transcript::Role::User);
        transcript.append(text);
        transcript.rows.into_iter().map(|row| row.text).collect()
    }

    #[test]
    fn a_link_across_a_chunk_boundary_is_found_whole() {
        let url = "https://github.com/acme/app/pull/1142";
        for cut in [
            "https://github.com/acme/app/pull/11",
            "https://github.com/acme/app/pull/",
        ] {
            let text = format!(
                "{}{url} please review\nthe rest",
                "x".repeat(crate::transcript::ROW_BYTES - cut.len())
            );
            let mut stored = chunks(&text);
            assert!(stored[0].ends_with(cut), "the fixture splits the link");
            assert_ne!(
                parse_user_message_link(&stored[0]).and_then(|f| f.link.github_work_item),
                Some(GithubWorkItemLink {
                    kind: "pr",
                    repo: "acme/app".into(),
                    number: 1142
                })
            );
            let (chunk, found) = link_in_chunks(&mut stored).unwrap();
            assert_eq!(stored.concat(), text);
            assert_eq!(&stored[chunk][found.range.clone()], url);
            assert_eq!(found.link.github_work_item.unwrap().number, 1142);
            assert!(stored.iter().all(|chunk| chunk.matches('\n').count() <= 12));
        }
    }

    #[test]
    fn a_link_inside_one_chunk_keeps_the_chunks() {
        let text = format!("{}\nsee https://example.com/a.", "line\n".repeat(30));
        let mut stored = chunks(&text);
        let before = stored.clone();
        let (chunk, found) = link_in_chunks(&mut stored).unwrap();
        assert_eq!(stored, before);
        assert_eq!(&stored[chunk][found.range], "https://example.com/a");
        assert_eq!(link_in_chunks(&mut vec!["no links".into()]), None);
    }

    #[test]
    fn the_first_link_keeps_the_text_around_it() {
        let text = "hey lets review this pr\n\nhttps://github.com/hardbeat920/monocode/pull/1142 its for the native one";
        let found = parse_user_message_link(text).unwrap();
        assert_eq!(&text[..found.range.start], "hey lets review this pr\n\n");
        assert_eq!(&text[found.range.end..], " its for the native one");
        assert_eq!(
            found.link.github_work_item,
            Some(GithubWorkItemLink {
                kind: "pr",
                repo: "hardbeat920/monocode".into(),
                number: 1142,
            })
        );
        assert_eq!(found.link.host, "github.com");
    }

    #[test]
    fn trailing_punctuation_and_unbalanced_brackets_stay_text() {
        let text = "(see https://www.Example.com/a_(b)/c?q=1#x).";
        let found = parse_user_message_link(text).unwrap();
        assert_eq!(
            &text[found.range.clone()],
            "https://www.Example.com/a_(b)/c?q=1#x"
        );
        assert_eq!(found.link.host, "example.com");
        assert_eq!(found.link.display_url, "example.com/a_(b)/c?q=1#x");
        assert_eq!(found.link.github_work_item, None);
    }

    #[test]
    fn only_numbered_github_issues_and_pulls_are_work_items() {
        let item = |text: &str| parse_user_message_link(text).and_then(|f| f.link.github_work_item);
        assert_eq!(
            item("https://GitHub.com/a/b/Issues/7/").map(|i| (i.kind, i.number)),
            Some(("issue", 7))
        );
        assert_eq!(
            item("https://github.com/a/b/pull/12/files").map(|i| i.repo),
            Some("a/b".into())
        );
        for text in [
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/pull/012",
            "https://github.com/a/b/pull/12abc",
            "https://github.com/a/b/commit/12",
            "https://github.com/a/b/pull",
            "https://gist.github.com/a/b/pull/1",
            "https://github.com/a%2Fx/b/pull/1",
            "https://github.com/a%ZZ/b/pull/1",
        ] {
            assert_eq!(item(text), None, "{text}");
        }
        assert_eq!(
            parse_user_message_link("https://user:pw@github.com/a/b/pull/1"),
            None
        );
        assert_eq!(parse_user_message_link("no links here"), None);
    }

    #[test]
    fn summaries_drop_markdown_syntax() {
        assert_eq!(
            plain_text_summary(
                "## Summary\n\n![shot](a.png) Fixes [the bug](https://x.y) in `foo_bar`.\n- <b>one</b>\n> two"
            ),
            "Summary Fixes the bug in foo bar . one two"
        );
    }
}
