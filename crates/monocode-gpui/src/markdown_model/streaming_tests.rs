use super::*;

fn content(tree: &BlockTree) -> Vec<&Block> {
    tree.blocks.iter().map(|block| &block.block).collect()
}

#[test]
fn appends_and_display_repairs_match_full_parses_at_every_character() {
    let samples = [
        "Intro **bold** café.\n\nAnother *paragraph*.\n\nLast words.",
        "Intro\n\nHeading\n---\n\na | b\n-- | --\nc | d\n",
        "# heading\n\n- first\n\n  paragraph\n\n3. next\n\nend",
        "before\n\n> quote\ncontinued\n\n> second\n\nend",
        ">a\n|b\n>|-c\n\nend\n\nmore",
        "before\n\n```rust\nlet x = **literal**;\n```\n\ntext **open",
        "[docs][ref]\n\nfirst\n\nsecond\n\n[ref]: https://example.com\n",
        "[docs]\n\n> [docs]: https://example.com\n\nend",
        "first\n\nRead [the docs](https://example.com/path) and `code`.",
        "first\n\n<div>\nignored\n</div>\n\nlast paragraph",
        "a\n\n$$x^2$$\n\n- [x] task\n  - nested\n\nlast",
        "first\n\n![image](file.png)\n\n***\n\n    indented\n\nlast",
        "<a>\n```\n_\n\n---\n# \n3- # a```\n",
        "é|```\n$$x$$`>---\n`\n\n$$x$$",
        "_3[x]$$x$$[x]. - >\n- a",
        "```ts\ntype A = { [key: string]: T };\n```\n\nafter **bold",
        "# Title\nIntro `code` line\n## Next\nmore `x` and <b here\n\n<span",
        "- a\n- b `c`\n- d **e\n\n[r]: /u\n\n[r] *x",
        "> q `a`\n> **b\n\nend [l](http://x",
        "see https://a.com/a_b?x=1&y=2, www.a.com and me@a.com.\n\nnext",
        "see https://github.com/x/y/blob/main/__init__.py and **bold https://a.com/x**y** end",
        "*a https://x.com/*b* c* me@a.__b__.com https://a.com/_x and more_\n\n|h|\n|-|\n|https://a.com/x&amp;|y|",
    ];
    for source in samples {
        let mut parser = MarkdownParser::default();
        for end in (0..=source.len()).filter(|&at| source.is_char_boundary(at)) {
            let text = &source[..end];
            parser.set_text(text);
            assert_eq!(
                content(parser.tree()),
                content(&parse_full(text)),
                "canonical {text:?}"
            );
            assert_eq!(
                content(&parser.display_tree()),
                content(&parse_full(&mend_stream(text))),
                "display {text:?}"
            );
        }
        parser.set_text("replacement **open");
        assert_eq!(
            content(parser.tree()),
            content(&parse_full("replacement **open"))
        );
        assert_eq!(
            content(&parser.display_tree()),
            content(&parse_full(&mend_stream("replacement **open")))
        );
    }
}

#[test]
fn mixed_markdown_appends_preserve_canonical_and_display_semantics() {
    let pieces = [
        "a",
        "é",
        "\n",
        "\n\n",
        "- ",
        ">",
        "3",
        ". ",
        "**",
        "_",
        "`",
        "```\n",
        "# ",
        "---\n",
        "|",
        "[x]",
        "[r]: /url\n",
        "<a>",
        "$$x$$",
        "<b ",
        "~~",
        "* ",
        "](",
        "[k: v]: ",
    ];
    let mut seed = 41u64;
    for _ in 0..150 {
        let mut source = String::new();
        let mut parser = MarkdownParser::default();
        for _ in 0..30 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            source.push_str(pieces[(seed as usize >> 16) % pieces.len()]);
            parser.set_text(&source);
            assert_eq!(
                content(parser.tree()),
                content(&parse_full(&source)),
                "{source:?}"
            );
            assert_eq!(
                content(&parser.display_tree()),
                content(&parse_full(&mend_stream(&source))),
                "display {source:?}"
            );
        }
    }
}

#[test]
fn stable_blocks_and_display_trees_are_reused_and_parse_work_stays_in_the_tail() {
    let mut parser = MarkdownParser::default();
    let mut text = String::new();
    for n in 0..400 {
        text.push_str(&format!("Paragraph {n} with **formatted** text.\n\n"));
        parser.set_text(&text);
        let display = parser.display_tree();
        let repeated = parser.display_tree();
        assert!(
            display
                .blocks
                .iter()
                .zip(&repeated.blocks)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
    }
    assert!(
        parser.parsed_bytes < text.len() * 4,
        "{} bytes parsed for {} bytes of text",
        parser.parsed_bytes,
        text.len()
    );
    let first = parser.tree.blocks[0].clone();
    text.push_str("last");
    parser.set_text(&text);
    assert!(Arc::ptr_eq(&first, &parser.tree.blocks[0]));
    parser.finish_display();
    assert!(parser.display.is_none());
}

#[test]
fn streaming_work_stays_linear_with_code_headings_and_bracketed_fences() {
    // Parse and repair work for a message streamed 17 bytes at a time.
    let work = |source: &str| {
        let mut parser = MarkdownParser::default();
        let mut end = 0;
        while end < source.len() {
            end = (end + 17).min(source.len());
            while !source.is_char_boundary(end) {
                end += 1;
            }
            parser.set_text(&source[..end]);
            parser.display_tree();
        }
        assert!(!parser.definitions);
        (parser.parsed_bytes, parser.mended_bytes)
    };
    for section in [
        "Call `run()` with `--fast` and **bold** text.\n\n",
        "## Step\nDo `thing` now, then *more*.\n\n",
        "```ts\ntype A = { [key: string]: T };\n```\n\nAfter `it`.\n\n",
    ] {
        let (parsed, mended) = work(&section.repeat(200));
        let (parsed_twice, mended_twice) = work(&section.repeat(400));
        assert!(
            parsed_twice * 10 < parsed * 25,
            "{section:?}: {parsed} then {parsed_twice}"
        );
        assert!(
            mended_twice * 10 < mended * 25,
            "{section:?}: {mended} then {mended_twice}"
        );
    }
}

#[test]
fn a_reference_definition_anywhere_resolves_links_before_it() {
    let source = "See [docs].\n\nMore text.\n\nAnd more.\n\n[docs]: https://example.com\n";
    let mut parser = MarkdownParser::default();
    for end in 1..=source.len() {
        parser.set_text(&source[..end]);
    }
    assert!(parser.definitions);
    assert_eq!(content(parser.tree()), content(&parse_full(source)));
}

#[test]
fn only_an_unfinished_tag_at_the_end_is_hidden() {
    assert_eq!(mend_stream("Use <b and more text"), "Use <b and more text");
    assert_eq!(mend_stream("Then a <b"), "Then a ");
    assert_eq!(mend_stream("Then a </spa\n"), "Then a ");
    assert_eq!(mend_stream("Then a <b>bold"), "Then a <b>bold");
}

#[test]
fn delimiters_on_a_long_line_scan_it_once() {
    let line = "a *b* c < d _e_ ".repeat(2000);
    PROSE_SCANS.with(|scans| scans.set(0));
    mend_prose(&line);
    let scans = PROSE_SCANS.with(std::cell::Cell::get);
    assert!(
        scans <= line.len(),
        "{scans} bytes scanned for {}",
        line.len()
    );
}

#[test]
fn the_summary_is_made_once_per_text() {
    let calls = std::cell::Cell::new(0);
    let summarize = |tree: &BlockTree| {
        calls.set(calls.get() + 1);
        tree.blocks.len().to_string()
    };
    let mut parser = MarkdownParser::default();
    parser.set_text("First\n\nsecond");
    assert_eq!(parser.summary(summarize), "2");
    assert_eq!(parser.summary(summarize), "2");
    assert_eq!(calls.get(), 1);
    parser.set_text("First\n\nsecond\n\nthird");
    assert_eq!(parser.summary(summarize), "3");
    assert_eq!(calls.get(), 2);
}
