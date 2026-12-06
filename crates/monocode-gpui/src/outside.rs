//! What the app reaches beyond its own memory: provider CLIs, `git`, `gh`, the
//! network, and the OS threads that wake the main loop. `go_live` installs the
//! real set before the services; a context without it, such as the unit tests,
//! reaches none of it and the callers skip that work.
use crate::git_status;
use gpui::{App, Global};
use monocode_core::{
    accounts::Profile,
    catalog::{self, Model, RemoteCatalog},
    git::{Snapshot, naming},
    github_star::{self, StarStatus},
    inbox,
    mcp::{self, McpConnection},
    provider::{self, Kind, NativeCommand, Request},
    session_groups::{self, WorkItem},
    session_title::{self, GeneratedTitle, TextModel, WorkItemHint},
    skills::{self, DiscoveredSkill},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

pub(crate) trait Outside: Send + Sync {
    fn models(&self, kind: Kind, account: &Profile) -> Result<Vec<Model>, String>;
    fn remote_models(&self, project: &str, kind: Kind) -> Result<Vec<Model>, String>;
    fn remote_catalog(&self, project: &str) -> Result<RemoteCatalog, String>;
    fn binary(&self, kind: Kind) -> Option<PathBuf>;
    fn skills(&self, cwd: &str, disabled: Option<Vec<String>>) -> Vec<DiscoveredSkill>;
    fn mcp_discover(
        &self,
        cwd: &str,
        accounts: &mcp::Accounts,
    ) -> Result<Vec<McpConnection>, String>;
    /// The slash commands a Pi-family provider offers; empty when its binary is
    /// not installed.
    fn commands(
        &self,
        kind: Kind,
        cwd: &Path,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<NativeCommand>, String>;
    fn title(
        &self,
        text: TextModel,
        cwd: &Path,
        message: &str,
        cancel: Arc<AtomicBool>,
    ) -> Option<GeneratedTitle>;
    fn work_item(&self, message: &str, cwd: &Path, hint: Option<&WorkItemHint>)
    -> Option<WorkItem>;
    fn worktree_branch(
        &self,
        text: TextModel,
        cwd: &Path,
        message: &str,
        cancel: Arc<AtomicBool>,
    ) -> Option<String>;
    fn git_status(&self, cwd: &Path) -> Result<Snapshot, String>;
    fn github_star(&self) -> StarStatus;
    fn inbox_list(
        &self,
        service: &inbox::Service,
        projects: &[PathBuf],
        state: &inbox::ViewState,
    ) -> inbox::Snapshot;
    /// Runs the provider CLI's browser sign-in for one account and waits for it.
    fn sign_in(&self, kind: Kind, profile: &Profile, cancel: Arc<AtomicBool>)
    -> Result<(), String>;
}

struct Live;

impl Outside for Live {
    fn models(&self, kind: Kind, account: &Profile) -> Result<Vec<Model>, String> {
        catalog::models_for_blocking(kind, account)
    }
    fn remote_models(&self, project: &str, kind: Kind) -> Result<Vec<Model>, String> {
        catalog::remote_models_blocking(project, kind.id())
    }
    fn remote_catalog(&self, project: &str) -> Result<RemoteCatalog, String> {
        catalog::remote_catalog_blocking(project)
    }
    fn binary(&self, kind: Kind) -> Option<PathBuf> {
        provider::resolve(kind)
    }
    fn skills(&self, cwd: &str, disabled: Option<Vec<String>>) -> Vec<DiscoveredSkill> {
        skills::list_skills_with_codex_plugins(cwd.into(), disabled).unwrap_or_default()
    }
    fn mcp_discover(
        &self,
        cwd: &str,
        accounts: &mcp::Accounts,
    ) -> Result<Vec<McpConnection>, String> {
        mcp::discover(cwd, accounts)
    }
    fn commands(
        &self,
        kind: Kind,
        cwd: &Path,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<NativeCommand>, String> {
        let Some(binary) = provider::resolve(kind) else {
            return Ok(Vec::new());
        };
        provider::discover_commands(
            Request {
                owner: None,
                kind,
                binary,
                cwd: cwd.into(),
                prompt: String::new(),
                provider_id: None,
                model: None,
                settings: Default::default(),
                turn: Default::default(),
            },
            cancel,
        )
    }
    fn title(
        &self,
        text: TextModel,
        cwd: &Path,
        message: &str,
        cancel: Arc<AtomicBool>,
    ) -> Option<GeneratedTitle> {
        session_title::generate_for(text, cwd, message, cancel)
    }
    fn work_item(
        &self,
        message: &str,
        cwd: &Path,
        hint: Option<&WorkItemHint>,
    ) -> Option<WorkItem> {
        session_groups::resolve_work_item(message, cwd, hint)
    }
    fn worktree_branch(
        &self,
        text: TextModel,
        cwd: &Path,
        message: &str,
        cancel: Arc<AtomicBool>,
    ) -> Option<String> {
        naming::generate(text, cwd, message, cancel)
    }
    fn git_status(&self, cwd: &Path) -> Result<Snapshot, String> {
        git_status::load(cwd)
    }
    fn github_star(&self) -> StarStatus {
        github_star::status_blocking()
    }
    fn inbox_list(
        &self,
        service: &inbox::Service,
        projects: &[PathBuf],
        state: &inbox::ViewState,
    ) -> inbox::Snapshot {
        service.list(projects, state)
    }
    fn sign_in(
        &self,
        kind: Kind,
        profile: &Profile,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        monocode_core::accounts::authenticate(
            kind,
            profile,
            monocode_core::accounts::AuthAction::SignIn,
            cancel,
        )
    }
}

struct Installed(Arc<dyn Outside>);
impl Global for Installed {}

/// Set only with `Live`: a test that installs its own `Outside` still runs
/// on the test executor.
struct Threads;
impl Global for Threads {}

pub(crate) fn go_live(cx: &mut App) {
    install(Arc::new(Live), cx);
    cx.set_global(Threads);
}

pub(crate) fn install(outside: Arc<dyn Outside>, cx: &mut App) {
    cx.set_global(Installed(outside));
}

pub(crate) fn get(cx: &App) -> Option<Arc<dyn Outside>> {
    cx.try_global::<Installed>().map(|live| live.0.clone())
}

/// Whether the app runs on real threads and an OS, rather than on the test
/// executor, which cannot be woken from another thread.
pub(crate) fn live(cx: &App) -> bool {
    cx.has_global::<Threads>()
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    pub(crate) type InboxList =
        Arc<dyn Fn(&[PathBuf], &inbox::ViewState) -> inbox::Snapshot + Send + Sync>;

    /// Answers from memory what `Live` asks of the machine.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub models: Vec<Model>,
        pub title: Option<String>,
        pub work_item: Option<WorkItem>,
        pub branch: Option<String>,
        pub missing: Vec<Kind>,
        pub skills: Vec<DiscoveredSkill>,
        pub commands: Vec<NativeCommand>,
        /// What a sign-in answers; `None` means it succeeds.
        pub sign_in_error: Option<String>,
        pub inbox_list: Option<InboxList>,
        /// The seam methods asked so far, in order.
        pub asked: std::sync::Mutex<Vec<&'static str>>,
    }

    impl Fake {
        pub(crate) fn asked(&self, method: &str) -> usize {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .filter(|asked| **asked == method)
                .count()
        }
        fn ask(&self, method: &'static str) {
            self.asked.lock().unwrap().push(method);
        }
    }

    impl Outside for Fake {
        fn models(&self, _: Kind, _: &Profile) -> Result<Vec<Model>, String> {
            self.ask("models");
            Ok(self.models.clone())
        }
        fn remote_models(&self, _: &str, _: Kind) -> Result<Vec<Model>, String> {
            Ok(self.models.clone())
        }
        fn remote_catalog(&self, _: &str) -> Result<RemoteCatalog, String> {
            Err("no remote host".into())
        }
        fn binary(&self, kind: Kind) -> Option<PathBuf> {
            self.ask("binary");
            (!self.missing.contains(&kind)).then(|| PathBuf::from("/fake").join(kind.id()))
        }
        fn skills(&self, _: &str, _: Option<Vec<String>>) -> Vec<DiscoveredSkill> {
            self.ask("skills");
            self.skills.clone()
        }
        fn mcp_discover(&self, _: &str, _: &mcp::Accounts) -> Result<Vec<McpConnection>, String> {
            self.ask("mcp_discover");
            Ok(Vec::new())
        }
        fn commands(
            &self,
            _: Kind,
            _: &Path,
            _: Arc<AtomicBool>,
        ) -> Result<Vec<NativeCommand>, String> {
            self.ask("commands");
            Ok(self.commands.clone())
        }
        fn title(
            &self,
            _: TextModel,
            _: &Path,
            _: &str,
            _: Arc<AtomicBool>,
        ) -> Option<GeneratedTitle> {
            self.title.clone().map(|title| GeneratedTitle {
                title,
                work_item: None,
            })
        }
        fn work_item(&self, message: &str, _: &Path, _: Option<&WorkItemHint>) -> Option<WorkItem> {
            self.work_item
                .clone()
                .or_else(|| session_groups::parse_github_work_item(message))
        }
        fn worktree_branch(
            &self,
            _: TextModel,
            _: &Path,
            _: &str,
            _: Arc<AtomicBool>,
        ) -> Option<String> {
            self.branch.clone()
        }
        fn git_status(&self, _: &Path) -> Result<Snapshot, String> {
            Err("no git".into())
        }
        fn github_star(&self) -> StarStatus {
            StarStatus::Unavailable
        }
        fn inbox_list(
            &self,
            _: &inbox::Service,
            projects: &[PathBuf],
            state: &inbox::ViewState,
        ) -> inbox::Snapshot {
            self.ask("inbox_list");
            self.inbox_list
                .as_ref()
                .map(|list| list(projects, state))
                .unwrap_or_default()
        }
        fn sign_in(&self, _: Kind, _: &Profile, _: Arc<AtomicBool>) -> Result<(), String> {
            self.ask("sign_in");
            self.sign_in_error.clone().map_or(Ok(()), Err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn a_test_double_answers_without_moving_work_off_the_test_executor(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| install(Arc::new(fake::Fake::default()), cx));
        let beaten = Rc::new(Cell::new(false));
        cx.spawn({
            let beaten = beaten.clone();
            async move |mut cx| {
                crate::pulse::beat(&mut cx).await;
                beaten.set(true);
            }
        })
        .detach();
        cx.run_until_parked();
        assert!(
            beaten.get(),
            "the beat waited for a clock tests never advance"
        );
        cx.update(|cx| {
            assert!(get(cx).is_some());
            assert!(!live(cx));
        });
    }
}
