//! Settings discovery runs on a worker; rendering never probes CLIs or Git.
use monocode_core::{
    git, mcp,
    provider::{self, Kind},
};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug)]
pub(super) struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: String,
    pub provider: String,
}
#[derive(Clone, Debug)]
pub(super) struct McpServer {
    pub name: String,
    pub provider: mcp::Provider,
    pub scope: mcp::Scope,
    pub path: PathBuf,
    pub transport: String,
    pub status: String,
}
#[derive(Default)]
pub(super) struct Discovery {
    pub binaries: Vec<(Kind, Option<PathBuf>)>,
    pub skills: Vec<Skill>,
    /// Counts the times `skills` was found, so a filter of it knows when
    /// to filter again.
    pub skills_found: u64,
    pub mcp: Vec<McpServer>,
    pub mcp_error: Option<String>,
    pub worktrees: ResultTrees,
}
#[derive(Clone, Debug)]
pub(super) struct Tree {
    pub tree: git::Worktree,
    pub locked: bool,
    pub dirty: Option<bool>,
    pub unpushed: usize,
}
#[derive(Default)]
pub(super) struct ResultTrees {
    pub trees: Vec<Tree>,
    pub branches: Vec<git::Branch>,
    pub default_root: PathBuf,
    pub main: String,
    pub error: Option<String>,
}
/// What a page lists from disk, the CLIs and Git, found when it first shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Part {
    Binaries,
    Skills,
    Mcp,
    Worktrees,
}
impl Part {
    pub(super) fn of(section: super::Section) -> Option<Part> {
        use super::Section;
        match section {
            Section::Providers => Some(Part::Binaries),
            Section::Skills => Some(Part::Skills),
            Section::Mcp => Some(Part::Mcp),
            Section::Worktrees => Some(Part::Worktrees),
            _ => None,
        }
    }
}
/// One part's findings, for [`Discovery::store`].
pub(super) enum Found {
    Binaries(Vec<(Kind, Option<PathBuf>)>),
    Skills(Vec<Skill>),
    Mcp(Result<Vec<McpServer>, String>),
    Worktrees(ResultTrees),
}
impl Discovery {
    pub(super) fn store(&mut self, found: Found) {
        match found {
            Found::Binaries(binaries) => self.binaries = binaries,
            Found::Skills(skills) => {
                self.skills = skills;
                self.skills_found += 1;
            }
            Found::Mcp(Ok(servers)) => {
                self.mcp = servers;
                self.mcp_error = None;
            }
            Found::Mcp(Err(error)) => {
                self.mcp = Vec::new();
                self.mcp_error = Some(error);
            }
            Found::Worktrees(worktrees) => self.worktrees = worktrees,
        }
    }
}
pub(super) fn discover(cwd: &str, part: Part, accounts: &mcp::Accounts) -> Found {
    match part {
        Part::Binaries => Found::Binaries(
            Kind::ALL
                .into_iter()
                .map(|k| (k, provider::resolve(k)))
                .collect(),
        ),
        Part::Skills => Found::Skills(
            monocode_core::skills::list_skills(cwd.into(), None)
                .unwrap_or_default()
                .into_iter()
                .map(|s| Skill {
                    name: s.name,
                    description: s.description,
                    path: PathBuf::from(s.path),
                    scope: s.scope,
                    provider: s.source,
                })
                .collect(),
        ),
        Part::Mcp => Found::Mcp(mcp::discover(cwd, accounts).map(|servers| {
            servers
                .into_iter()
                .map(|s| McpServer {
                    name: s.name,
                    provider: s.provider,
                    scope: s.scope,
                    path: s.config_path.into(),
                    transport: s.transport,
                    status: if s.enabled { "Configured" } else { "Disabled" }.into(),
                })
                .collect()
        })),
        Part::Worktrees => Found::Worktrees(worktrees(cwd)),
    }
}
fn worktrees(cwd: &str) -> ResultTrees {
    let mut found = ResultTrees::default();
    if cwd.is_empty() {
        return found;
    }
    match git::snapshot(Path::new(cwd)) {
        Ok(s) => {
            if let Some(main) = s.worktrees.first() {
                found.main = main.path.clone();
                found.default_root =
                    monocode_core::worktree_management::default_root(Path::new(&main.path));
            }
            found.branches = s.branches;
            found.trees = s
                .worktrees
                .into_iter()
                .filter(|t| !t.main)
                .map(|tree| {
                    let status =
                        monocode_core::worktree_management::status_blocking(Path::new(cwd), &tree);
                    Tree {
                        tree,
                        locked: status.0,
                        dirty: status.1,
                        unpushed: status.2,
                    }
                })
                .collect();
        }
        Err(e) => found.error = Some(e),
    }
    found
}
