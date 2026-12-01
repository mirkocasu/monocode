//! What every surface that colours code agrees on: which language a file or
//! fence is, what kinds of token it has, and the line highlighter for the
//! languages the editor has no Tree-sitter grammar for. Kinds are typed and
//! resolved to colours by `theme`, so a highlight stays valid across themes.
use serde::{Deserialize, Deserializer};
use std::{ops::Range, sync::OnceLock};
use syntect::{
    easy::HighlightLines,
    highlighting::{Color, StyleModifier, Theme, ThemeItem},
    parsing::SyntaxSet,
    util::LinesWithEndings,
};

/// The groups of the editor palettes, in `PAINTED` order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum SyntaxKind {
    #[default]
    Plain,
    Keyword,
    Callable,
    String,
    Type,
    Tag,
    Number,
    Comment,
    Property,
    Meta,
    Invalid,
    Heading,
}
impl SyntaxKind {
    pub(crate) const PAINTED: [SyntaxKind; 11] = [
        Self::Keyword,
        Self::Callable,
        Self::String,
        Self::Type,
        Self::Tag,
        Self::Number,
        Self::Comment,
        Self::Property,
        Self::Meta,
        Self::Invalid,
        Self::Heading,
    ];
    /// The group's name in `editor-palettes.json` and in the `--syntax-*`
    /// variables of the bundled editor scripts.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Keyword => "keyword",
            Self::Callable => "callable",
            Self::String => "string",
            Self::Type => "type",
            Self::Tag => "tag",
            Self::Number => "number",
            Self::Comment => "comment",
            Self::Property => "property",
            Self::Meta => "meta",
            Self::Invalid => "invalid",
            Self::Heading => "heading",
        }
    }
    /// The index of the kind in a palette of `PAINTED`; Plain has none.
    pub(crate) fn painted(self) -> Option<usize> {
        (self as usize).checked_sub(1)
    }
    /// The bundled QuickJS scripts name token kinds as CSS variables; this is
    /// the one place that format is read.
    fn from_css(css: &str) -> Self {
        if css == "var(--color-markdown-heading)" {
            return Self::Heading;
        }
        css.strip_prefix("var(--syntax-")
            .and_then(|name| name.strip_suffix(')'))
            .and_then(|name| Self::PAINTED.into_iter().find(|kind| kind.key() == name))
            .unwrap_or(Self::Plain)
    }
}
impl<'de> Deserialize<'de> for SyntaxKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_css(&String::deserialize(deserializer)?))
    }
}

/// Languages the editor has a Tree-sitter grammar for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Lang {
    JavaScript,
    TypeScript,
    Tsx,
    Json,
    Css,
    Html,
    Python,
    Rust,
    Go,
    Bash,
    C,
    Cpp,
    Java,
    Yaml,
    Toml,
    Ruby,
    Zig,
}

pub(crate) struct LangConfig {
    pub lang: Lang,
    /// Lowercase, without the dot. The first is what a file of the language is
    /// usually called, and what a fence tag is shown as.
    extensions: &'static [&'static str],
    /// Whole lowercase file names.
    filenames: &'static [&'static str],
    /// Fence tags that are not extensions.
    aliases: &'static [&'static str],
    /// Syntax errors are reported for the language.
    pub lint: bool,
    /// Extensions of the language that are not linted.
    unlinted: &'static [&'static str],
    /// Neovim-style queries let a later pattern override an earlier one on
    /// the same node.
    pub later_patterns_win: bool,
    /// The queries use `#lua-match?`, which Tree-sitter does not evaluate;
    /// their patterns are plain regexes, so they run as `#match?`.
    pub lua_match_queries: bool,
}

const fn config(
    lang: Lang,
    extensions: &'static [&'static str],
    aliases: &'static [&'static str],
) -> LangConfig {
    LangConfig {
        lang,
        extensions,
        filenames: &[],
        aliases,
        lint: false,
        unlinted: &[],
        later_patterns_win: false,
        lua_match_queries: false,
    }
}

static LANGS: [LangConfig; 17] = [
    LangConfig {
        lint: true,
        ..config(
            Lang::JavaScript,
            &["js", "jsx", "mjs", "cjs"],
            &["javascript"],
        )
    },
    LangConfig {
        lint: true,
        unlinted: &["mts", "cts"],
        ..config(Lang::TypeScript, &["ts", "mts", "cts"], &["typescript"])
    },
    LangConfig {
        lint: true,
        ..config(Lang::Tsx, &["tsx"], &[])
    },
    LangConfig {
        lint: true,
        unlinted: &["jsonc"],
        ..config(Lang::Json, &["json", "jsonc"], &[])
    },
    LangConfig {
        lint: true,
        ..config(Lang::Css, &["css"], &[])
    },
    LangConfig {
        lint: true,
        ..config(Lang::Html, &["html", "htm"], &[])
    },
    LangConfig {
        lint: true,
        ..config(Lang::Python, &["py"], &["python"])
    },
    config(Lang::Rust, &["rs"], &["rust"]),
    config(Lang::Go, &["go"], &[]),
    LangConfig {
        filenames: &[".bashrc", ".bash_profile", ".zshrc", ".zprofile"],
        ..config(Lang::Bash, &["sh", "bash", "zsh"], &["bash", "shell"])
    },
    config(Lang::C, &["c"], &[]),
    config(
        Lang::Cpp,
        &["cpp", "h", "cc", "cxx", "hh", "hpp", "hxx"],
        &[],
    ),
    config(Lang::Java, &["java"], &[]),
    config(Lang::Yaml, &["yaml", "yml"], &[]),
    config(Lang::Toml, &["toml"], &[]),
    LangConfig {
        filenames: &["gemfile", "rakefile"],
        ..config(Lang::Ruby, &["rb", "rake"], &[])
    },
    // The pinned Zig grammar rejects valid modern asm clobbers, so its files
    // are not linted.
    LangConfig {
        later_patterns_win: true,
        lua_match_queries: true,
        ..config(Lang::Zig, &["zig"], &[])
    },
];

impl Lang {
    pub(crate) fn config(self) -> &'static LangConfig {
        LANGS
            .iter()
            .find(|config| config.lang == self)
            .expect("every language has a config")
    }
}

const MARKDOWN_EXTENSIONS: [&str; 3] = ["md", "mdx", "markdown"];
/// Extensions the editor expands abbreviations in.
const MARKUP_EXTENSIONS: [&str; 4] = ["html", "htm", "jsx", "tsx"];
/// Fence tags that name a syntect language without being a file extension.
const FENCE_ALIASES: [(&str, &str); 1] = [("markdown", "md")];
/// What syntect knows the same language as. Lock files stay plain: most of
/// them (Cargo, yarn, Gemfile, poetry) are not JSON.
const SYNTECT_EXTENSIONS: [(&str, &str); 4] = [
    ("jsonc", "json"),
    ("mts", "ts"),
    ("cts", "ts"),
    ("zsh", "sh"),
];
const PLAIN_EXTENSIONS: [&str; 4] = ["txt", "text", "plaintext", "log"];

fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase()
}
fn extension_of(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(_, extension)| extension)
}
fn lang_for_extension(extension: &str) -> Option<&'static LangConfig> {
    LANGS
        .iter()
        .find(|config| config.extensions.contains(&extension))
}

pub(crate) fn is_markdown(path: &str) -> bool {
    extension_of(&file_name(path)).is_some_and(|ext| MARKDOWN_EXTENSIONS.contains(&ext))
}
pub(crate) fn is_svg(path: &str) -> bool {
    extension_of(&file_name(path)) == Some("svg")
}
pub(crate) fn is_expandable_markup(path: &str) -> bool {
    extension_of(&file_name(path))
        .is_some_and(|ext| MARKUP_EXTENSIONS.contains(&ext) || MARKDOWN_EXTENSIONS.contains(&ext))
}

/// How to highlight a file or a fence: the grammar the editor has for it, if
/// any, and the extension it is called by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Syntax {
    pub grammar: Option<Lang>,
    /// What a file of this language is called, as the fence's icon shows it.
    pub extension: String,
}
impl Syntax {
    /// None for a file that has no language to colour (no extension, or prose).
    pub(crate) fn for_path(path: &str) -> Option<Self> {
        let name = file_name(path);
        let by_name = LANGS
            .iter()
            .find(|config| config.filenames.contains(&name.as_str()))
            .map(|config| (Some(config.lang), config.extensions[0]))
            .or(match name.as_str() {
                "makefile" | "gnumakefile" => Some((None, "makefile")),
                "dockerfile" => Some((None, "Dockerfile")),
                _ => None,
            });
        if let Some((grammar, extension)) = by_name {
            return Some(Self {
                grammar,
                extension: extension.into(),
            });
        }
        let extension = extension_of(&name)?;
        if extension.is_empty() || PLAIN_EXTENSIONS.contains(&extension) {
            return None;
        }
        Some(Self::for_extension(extension))
    }

    /// A fence's tag: a language name or an extension.
    pub(crate) fn for_fence(tag: &str) -> Self {
        let tag = tag.to_lowercase();
        let tag = tag.as_str();
        let named = LANGS
            .iter()
            .find(|config| config.aliases.contains(&tag))
            .map(|config| config.extensions[0])
            .or_else(|| {
                FENCE_ALIASES
                    .iter()
                    .find_map(|(alias, extension)| (*alias == tag).then_some(*extension))
            });
        Self::for_extension(named.unwrap_or(tag))
    }

    fn for_extension(extension: &str) -> Self {
        Self {
            grammar: lang_for_extension(extension).map(|config| config.lang),
            extension: extension.into(),
        }
    }

    /// Whether syntax errors are reported for a file at `path`.
    pub(crate) fn lints(path: &str) -> bool {
        let name = file_name(path);
        let extension = extension_of(&name).unwrap_or("");
        lang_for_extension(extension)
            .is_some_and(|config| config.lint && !config.unlinted.contains(&extension))
    }
}

pub(crate) struct HighlightRequest<'a> {
    pub source: &'a str,
    pub syntax: &'a Syntax,
}
pub(crate) struct HighlightSpan {
    pub range: Range<usize>,
    pub kind: SyntaxKind,
}
pub(crate) struct HighlightedDocument {
    pub lines: Vec<Vec<HighlightSpan>>,
}

/// Which scopes of syntect's bundled grammars are which kind. Everything else
/// is plain; operators and punctuation stay plain as they do in the editor.
const SCOPES: &[(SyntaxKind, &[&str])] = &[
    (SyntaxKind::Comment, &["comment"]),
    (SyntaxKind::String, &["string", "constant.character"]),
    (SyntaxKind::Number, &["constant.numeric"]),
    (
        SyntaxKind::Keyword,
        &[
            "keyword",
            "storage",
            "constant.language",
            "variable.language",
        ],
    ),
    (SyntaxKind::Plain, &["keyword.operator"]),
    (
        SyntaxKind::Callable,
        &[
            "entity.name.function",
            "support.function",
            "variable.function",
            "entity.name.label",
        ],
    ),
    (
        SyntaxKind::Type,
        &[
            "entity.name.type",
            "entity.name.class",
            "entity.name.struct",
            "entity.name.enum",
            "entity.name.namespace",
            "entity.other.inherited-class",
            "support.type",
            "support.class",
        ],
    ),
    (SyntaxKind::Tag, &["entity.name.tag"]),
    (
        SyntaxKind::Property,
        &[
            "support.type.property-name",
            "meta.object-literal.key",
            "variable.other.member",
            "variable.other.property",
            "entity.other.attribute-name",
        ],
    ),
    (
        SyntaxKind::Meta,
        &[
            "meta.annotation",
            "storage.type.annotation",
            "meta.preprocessor",
        ],
    ),
    (SyntaxKind::Invalid, &["invalid"]),
    (
        SyntaxKind::Heading,
        &["markup.heading", "entity.name.section"],
    ),
];

/// syntect only resolves scopes to colours, so the theme paints each kind as
/// a distinct colour whose red channel is the kind, read back by `kind_of`.
fn theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let marker = |kind: SyntaxKind| Color {
            r: kind as u8,
            g: 0,
            b: 0,
            a: 255,
        };
        let mut theme = Theme::default();
        theme.settings.foreground = Some(marker(SyntaxKind::Plain));
        for (kind, scopes) in SCOPES {
            for scope in *scopes {
                theme.scopes.push(ThemeItem {
                    scope: scope.parse().expect("scope selectors are valid"),
                    style: StyleModifier {
                        foreground: Some(marker(*kind)),
                        ..Default::default()
                    },
                });
            }
        }
        theme
    })
}
fn kind_of(color: Color) -> SyntaxKind {
    SyntaxKind::PAINTED
        .into_iter()
        .find(|kind| *kind as u8 == color.r)
        .unwrap_or(SyntaxKind::Plain)
}
fn syntaxes() -> &'static SyntaxSet {
    static SYNTAX: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAX.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// Highlights a document a line at a time, carrying the grammar's state from
/// line to line, so a long file can be coloured in pieces exactly as whole.
pub(crate) struct LineHighlighter {
    inner: HighlightLines<'static>,
}
impl LineHighlighter {
    pub(crate) fn new(syntax: &Syntax) -> Self {
        let set = syntaxes();
        let name = syntax.extension.as_str();
        let extension = SYNTECT_EXTENSIONS
            .iter()
            .find_map(|(from, to)| (*from == name).then_some(*to))
            .unwrap_or(name);
        let definition = set
            .find_syntax_by_extension(extension)
            .or_else(|| set.find_syntax_by_token(extension))
            .or_else(|| {
                matches!(extension, "ts" | "tsx" | "jsx")
                    .then(|| set.find_syntax_by_extension("js"))
                    .flatten()
            })
            .unwrap_or_else(|| set.find_syntax_plain_text());
        Self {
            inner: HighlightLines::new(definition, theme()),
        }
    }
    /// One line, with or without its line ending; spans cover its text only.
    pub(crate) fn line(&mut self, line: &str) -> Result<Vec<HighlightSpan>, ()> {
        let owned;
        let line = if line.ends_with('\n') {
            line
        } else {
            owned = format!("{line}\n");
            &owned
        };
        let text_end = line.trim_end_matches(['\n', '\r']).len();
        let mut spans = Vec::new();
        let mut offset = 0;
        for (style, text) in self
            .inner
            .highlight_line(line, syntaxes())
            .map_err(|_| ())?
        {
            let end = (offset + text.len()).min(text_end);
            if offset < end {
                spans.push(HighlightSpan {
                    range: offset..end,
                    kind: kind_of(style.foreground),
                });
            }
            offset += text.len();
        }
        Ok(spans)
    }
}

pub(crate) fn highlight(request: HighlightRequest<'_>) -> Result<HighlightedDocument, ()> {
    if request.source.len() > 500_000 {
        return Err(());
    }
    let mut highlighter = LineHighlighter::new(request.syntax);
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(request.source) {
        lines.push(highlighter.line(line)?);
    }
    Ok(HighlightedDocument { lines })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grammar(path: &str) -> Option<Lang> {
        Syntax::for_path(path).and_then(|syntax| syntax.grammar)
    }

    #[test]
    fn files_are_told_apart_by_name_then_extension() {
        assert_eq!(grammar("src/Main.RS"), Some(Lang::Rust));
        assert_eq!(grammar("a/b/c.tsx"), Some(Lang::Tsx));
        assert_eq!(grammar("lib.d.mts"), Some(Lang::TypeScript));
        assert_eq!(grammar("C:\\work\\a.py"), Some(Lang::Python));
        assert_eq!(grammar("/home/me/.zshrc"), Some(Lang::Bash));
        assert_eq!(grammar("Gemfile"), Some(Lang::Ruby));
        assert_eq!(Syntax::for_path("Gemfile").unwrap().extension, "rb");
        assert_eq!(grammar("build.zig.zon"), None);
        let makefile = Syntax::for_path("Makefile").unwrap();
        assert_eq!(
            (makefile.grammar, makefile.extension.as_str()),
            (None, "makefile")
        );
        assert_eq!(
            Syntax::for_path("Dockerfile").unwrap().extension,
            "Dockerfile"
        );
        assert_eq!(Syntax::for_path("yarn.lock").unwrap().extension, "lock");
        for prose in ["notes.txt", "x.LOG", "LICENSE", "dir/.hidden.", "a.text"] {
            assert_eq!(Syntax::for_path(prose), None, "{prose}");
        }
        assert!(is_markdown("docs/README.MD") && is_markdown("a.mdx") && !is_markdown("a.md.rs"));
        assert!(is_svg("logo.SVG") && !is_svg("logo.png"));
        assert!(is_expandable_markup("a.tsx") && is_expandable_markup("a.md"));
        assert!(!is_expandable_markup("a.ts"));
    }

    #[test]
    fn fence_tags_name_the_same_languages_as_file_extensions() {
        for (tag, grammar, extension) in [
            ("rust", Some(Lang::Rust), "rs"),
            ("rs", Some(Lang::Rust), "rs"),
            ("javascript", Some(Lang::JavaScript), "js"),
            ("typescript", Some(Lang::TypeScript), "ts"),
            ("tsx", Some(Lang::Tsx), "tsx"),
            ("TSX", Some(Lang::Tsx), "tsx"),
            ("python", Some(Lang::Python), "py"),
            ("bash", Some(Lang::Bash), "sh"),
            ("shell", Some(Lang::Bash), "sh"),
            ("markdown", None, "md"),
            ("text", None, "text"),
            ("diff", None, "diff"),
        ] {
            let syntax = Syntax::for_fence(tag);
            assert_eq!(
                (syntax.grammar, syntax.extension.as_str()),
                (grammar, extension),
                "{tag}"
            );
        }
    }

    fn kinds(tag: &str, source: &str) -> Vec<SyntaxKind> {
        highlight(HighlightRequest {
            source,
            syntax: &Syntax::for_fence(tag),
        })
        .unwrap()
        .lines
        .into_iter()
        .flatten()
        .map(|span| span.kind)
        .collect()
    }

    #[test]
    fn every_fence_alias_is_coloured_including_tsx() {
        let js = "const a = \"x\"; // note\n";
        for tag in ["js", "javascript", "jsx", "ts", "typescript", "tsx", "TSX"] {
            let kinds = kinds(tag, js);
            for kind in [SyntaxKind::Keyword, SyntaxKind::String, SyntaxKind::Comment] {
                assert!(kinds.contains(&kind), "{tag}: {kind:?}");
            }
        }
        for (tag, source) in [
            ("rust", "fn main() {}\n"),
            ("rs", "fn main() {}\n"),
            ("python", "def run(): pass\n"),
            ("py", "def run(): pass\n"),
            ("bash", "if true; then echo; fi\n"),
            ("shell", "if true; then echo; fi\n"),
            ("sh", "if true; then echo; fi\n"),
            ("markdown", "# Title\n"),
        ] {
            assert!(
                kinds(tag, source)
                    .iter()
                    .any(|kind| *kind != SyntaxKind::Plain),
                "{tag}"
            );
        }
        assert!(
            kinds("text", "if true; then \"x\" # y\n")
                .iter()
                .all(|kind| *kind == SyntaxKind::Plain)
        );
    }

    #[test]
    fn lock_files_are_left_plain_rather_than_read_as_json() {
        let cargo =
            "# This file is @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"memchr\"\n";
        for path in ["Cargo.lock", "yarn.lock", "Gemfile.lock"] {
            let doc = highlight(HighlightRequest {
                source: cargo,
                syntax: &Syntax::for_path(path).unwrap(),
            })
            .unwrap();
            assert!(
                doc.lines
                    .iter()
                    .flatten()
                    .all(|span| span.kind == SyntaxKind::Plain),
                "{path}"
            );
        }
    }

    #[test]
    fn token_kinds_read_the_scripts_css_variables_once() {
        let kind = |json: &str| serde_json::from_str::<SyntaxKind>(json).unwrap();
        assert_eq!(kind("\"var(--syntax-keyword)\""), SyntaxKind::Keyword);
        assert_eq!(kind("\"var(--syntax-heading)\""), SyntaxKind::Heading);
        assert_eq!(
            kind("\"var(--color-markdown-heading)\""),
            SyntaxKind::Heading
        );
        assert_eq!(kind("\"var(--syntax-typo)\""), SyntaxKind::Plain);
        for kind in SyntaxKind::PAINTED {
            let css = format!("\"var(--syntax-{})\"", kind.key());
            assert_eq!(serde_json::from_str::<SyntaxKind>(&css).unwrap(), kind);
            assert_eq!(
                kind.painted(),
                SyntaxKind::PAINTED.iter().position(|k| *k == kind)
            );
        }
    }

    #[test]
    fn the_editor_palette_has_a_colour_for_every_kind() {
        for kind in SyntaxKind::PAINTED {
            assert!(crate::theme::default_dark_syntax_rgb(kind).is_some());
        }
        assert_eq!(
            crate::theme::default_dark_syntax_rgb(SyntaxKind::Plain),
            None
        );
    }
}
