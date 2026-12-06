//! Settings discovery runs on a worker; rendering never probes CLIs or Git.
use crate::outside::Outside;
use monocode_core::{git, mcp, provider::Kind};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug)]
pub(super) struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: String,
    pub provider: String,
    pub origin: Option<&'static str>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum McpStatus {
    Configured,
    Disabled,
    Live(&'static str),
}
impl std::fmt::Display for McpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configured => f.write_str("Configured"),
            Self::Disabled => f.write_str("Disabled"),
            Self::Live(status) => f.write_str(status),
        }
    }
}
#[derive(Clone, Debug)]
pub(super) struct McpServer {
    pub name: String,
    pub provider: mcp::Provider,
    pub scope: mcp::Scope,
    pub path: PathBuf,
    pub transport: String,
    pub status: McpStatus,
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
/// What the page lists, asked of `outside`; without one nothing is found.
pub(super) fn discover(
    outside: Option<&dyn Outside>,
    cwd: &str,
    part: Part,
    accounts: &mcp::Accounts,
) -> Found {
    match part {
        Part::Binaries => Found::Binaries(
            Kind::ALL
                .into_iter()
                .map(|k| (k, outside.and_then(|outside| outside.binary(k))))
                .collect(),
        ),
        Part::Skills => Found::Skills(
            outside
                .map(|outside| outside.skills(cwd, None))
                .unwrap_or_default()
                .into_iter()
                .map(|s| Skill {
                    name: s.name,
                    description: s.description,
                    path: PathBuf::from(s.path),
                    scope: s.scope,
                    provider: s.source,
                    origin: s.origin,
                })
                .collect(),
        ),
        Part::Mcp => Found::Mcp(
            outside
                .map_or_else(
                    || Ok(Vec::new()),
                    |outside| outside.mcp_discover(cwd, accounts),
                )
                .map(|servers| {
                    servers
                        .into_iter()
                        .map(|s| McpServer {
                            name: s.name,
                            provider: s.provider,
                            scope: s.scope,
                            path: s.config_path.into(),
                            transport: s.transport,
                            status: if s.enabled {
                                McpStatus::Configured
                            } else {
                                McpStatus::Disabled
                            },
                        })
                        .collect()
                }),
        ),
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
                found.default_root = git::worktrees_root(Path::new(&main.path));
            }
            found.branches = s.branches;
            found.trees = s
                .worktrees
                .into_iter()
                .filter(|t| !t.main)
                .map(|tree| {
                    let (dirty, unpushed) =
                        monocode_core::worktree_management::status_blocking(&tree);
                    Tree {
                        tree,
                        dirty,
                        unpushed,
                    }
                })
                .collect();
        }
        Err(e) => found.error = Some(e),
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outside::fake::Fake;
    use monocode_core::skills::DiscoveredSkill;

    fn skill(name: &str) -> DiscoveredSkill {
        DiscoveredSkill {
            name: name.into(),
            description: String::new(),
            path: format!("/fake/{name}/SKILL.md"),
            scope: "user".into(),
            source: "claude".into(),
            origin: None,
        }
    }

    #[test]
    fn every_page_part_is_asked_of_the_seam() {
        let fake = Fake {
            missing: vec![Kind::Pi],
            skills: vec![skill("review")],
            ..Default::default()
        };
        let accounts = mcp::Accounts::default();
        let Found::Binaries(binaries) = discover(Some(&fake), "/p", Part::Binaries, &accounts)
        else {
            panic!("binaries");
        };
        assert!(
            binaries
                .iter()
                .all(|(kind, binary)| binary.is_some() == (*kind != Kind::Pi))
        );
        let Found::Skills(skills) = discover(Some(&fake), "/p", Part::Skills, &accounts) else {
            panic!("skills");
        };
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "review");
        let Found::Mcp(Ok(servers)) = discover(Some(&fake), "/p", Part::Mcp, &accounts) else {
            panic!("mcp");
        };
        assert!(servers.is_empty());
        assert_eq!(fake.asked("skills"), 1);
        assert_eq!(fake.asked("mcp_discover"), 1);
        assert_eq!(fake.asked("binary"), Kind::ALL.len());
    }

    #[test]
    fn without_a_seam_nothing_is_found() {
        let accounts = mcp::Accounts::default();
        let Found::Binaries(binaries) = discover(None, "/p", Part::Binaries, &accounts) else {
            panic!("binaries");
        };
        assert!(binaries.iter().all(|(_, binary)| binary.is_none()));
        let Found::Skills(skills) = discover(None, "/p", Part::Skills, &accounts) else {
            panic!("skills");
        };
        assert!(skills.is_empty());
        assert!(matches!(
            discover(None, "/p", Part::Mcp, &accounts),
            Found::Mcp(Ok(servers)) if servers.is_empty()
        ));
    }
}
