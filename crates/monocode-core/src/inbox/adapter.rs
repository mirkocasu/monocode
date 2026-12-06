//! What every provider implements, and the helpers the adapters share. An
//! adapter returns the shared Inbox types directly, so a field a provider
//! stops filling is a compile error here, not an empty value in the list.
use super::{
    Checks, Details, Diff, Item, OptionRow, PartialFailure, Provider, Status, Thread, ViewState,
};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(super) const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct ListRequest<'a> {
    pub projects: &'a [PathBuf],
    pub cwd: &'a Path,
    pub state: &'a ViewState,
    pub limit: u32,
}

#[derive(Default)]
pub(super) struct Listing {
    pub items: Vec<Item>,
    /// The teams or projects the user can hide, for the providers that have them.
    pub options: Vec<OptionRow>,
    /// Repositories whose fetch failed while other repositories succeeded.
    pub partial: Vec<PartialFailure>,
    /// True when at least one request filled `request.limit`.
    pub capped: bool,
}

pub struct Credentials {
    pub url: String,
    pub email: String,
    pub token: String,
}

pub(super) trait Adapter {
    fn status(&self) -> Result<Status, String>;
    /// Verifies and stores the credentials.
    fn connect(&self, credentials: Credentials) -> Result<Status, String>;
    /// Deletes the stored credentials; `url` is shown again by the dialog.
    fn disconnect(&self, url: &str) -> Result<Status, String>;
    fn list(&self, request: &ListRequest) -> Result<Listing, String>;
    fn details(&self, item: &Item) -> Result<Details, String>;
    fn thread(&self, item: &Item) -> Result<Thread, String>;
    fn comment(&self, item: &Item, body: &str, reply_to: &str) -> Result<String, String>;
    fn diff(&self, _item: &Item) -> Result<Diff, String> {
        Err("This issue has no pull request diff".into())
    }
    fn checks(&self, _item: &Item) -> Result<Checks, String> {
        Err("Only GitHub pull requests have checks".into())
    }
    fn action(&self, _item: &Item, _action: &str) -> Result<Item, String> {
        Err("Only GitHub pull requests can be merged or closed here".into())
    }
}

/// A credential file in the data folder, written readable by the user alone.
pub(super) struct ConfigFile(PathBuf);

impl ConfigFile {
    pub fn new(data_dir: &Path, name: &str) -> Self {
        Self(data_dir.join(name))
    }
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn read_text(&self) -> Result<Option<String>, String> {
        match std::fs::read_to_string(&self.0) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
    /// `invalid` is the message for a file that is not what the adapter wrote.
    pub fn read<T: DeserializeOwned>(&self, invalid: &str) -> Result<Option<T>, String> {
        self.read_text()?
            .map(|text| serde_json::from_str(&text).map_err(|_| invalid.to_string()))
            .transpose()
    }
    pub fn write_text(&self, text: &str) -> Result<(), String> {
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        crate::util::fsx::write_private(&self.0, text.as_bytes()).map_err(|error| error.to_string())
    }
    pub fn write<T: Serialize>(&self, value: &T) -> Result<(), String> {
        self.write_text(&serde_json::to_string(value).map_err(|error| error.to_string())?)
    }
    pub fn delete(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// `kind` is the item type the Inbox lists, `issue` or `pr`.
pub(super) fn validate_kind(kind: &str, provider: Provider) -> Result<(), String> {
    if kind == "issue" || kind == "pr" {
        Ok(())
    } else {
        Err(format!("Unknown {} task kind", provider.name()))
    }
}

pub(super) fn validate_item(kind: &str, number: i64, provider: Provider) -> Result<(), String> {
    validate_kind(kind, provider)?;
    if number <= 0 {
        return Err(format!("Invalid {} item number", provider.name()));
    }
    Ok(())
}

pub(super) fn encode_path_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// The repository of the checkout at `root` on the configured host: the
/// first remote `parse` accepts, `origin` before the others.
pub(super) fn repo_from_remotes(
    root: &Path,
    parse: impl Fn(&str) -> Option<String>,
    missing: &str,
) -> Result<String, String> {
    let output = crate::util::git::git(root)
        .login_path()
        .args(["config", "--get-regexp", r"^remote\..*\.url$"])
        .deadline(super::GIT_DEADLINE)
        .output()
        .map_err(|_| "Could not run git".to_string())?;
    if !output.status.success() && output.status.code() != Some(1) {
        return Err("Could not read git remotes".into());
    }
    pick_remote(&String::from_utf8_lossy(&output.stdout), parse).ok_or_else(|| missing.to_string())
}

fn pick_remote(config_lines: &str, parse: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut matches = Vec::new();
    for line in config_lines.lines() {
        let Some((name, remote)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if let Some(repo) = parse(remote.trim()) {
            matches.push((name == "remote.origin.url", repo));
        }
    }
    matches
        .iter()
        .find(|(origin, _)| *origin)
        .or_else(|| matches.first())
        .map(|(_, repo)| repo.clone())
}

/// One connection pool per provider: a refresh makes dozens of requests.
pub(super) fn shared_agent(
    cell: &'static OnceLock<ureq::Agent>,
    follow_redirects: bool,
) -> ureq::Agent {
    cell.get_or_init(|| {
        let builder = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT);
        if follow_redirects {
            builder.build()
        } else {
            builder.redirects(0).build()
        }
    })
    .clone()
}

/// Answers that change rarely and cost a process or a request to find out.
pub(super) struct Ttl<V>(LazyLock<Mutex<HashMap<String, (Instant, V)>>>);

impl<V: Clone> Ttl<V> {
    pub const fn new() -> Self {
        Self(LazyLock::new(|| Mutex::new(HashMap::new())))
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Instant, V)>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    /// Only a success is kept: a failure is asked again on the next refresh.
    pub fn get_or_try_insert(
        &self,
        key: &str,
        ttl: Duration,
        now: Instant,
        compute: impl FnOnce() -> Result<V, String>,
    ) -> Result<V, String> {
        if let Some((at, value)) = self.lock().get(key) {
            if now.saturating_duration_since(*at) < ttl {
                return Ok(value.clone());
            }
        }
        let value = compute()?;
        self.lock().insert(key.to_string(), (now, value.clone()));
        Ok(value)
    }
    pub fn forget(&self, key: &str) {
        self.lock().remove(key);
    }
    pub fn clear(&self) {
        self.lock().clear();
    }
}

/// Repositories of a checkout do not change between two refreshes.
pub(super) const REPO_TTL: Duration = Duration::from_secs(300);

static REPOS: Ttl<Vec<String>> = Ttl::new();

pub(super) fn cached_repos(
    provider: Provider,
    scope: &Path,
    project: &Path,
    discover: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<Vec<String>, String> {
    REPOS.get_or_try_insert(
        &format!(
            "{}\0{}\0{}",
            provider.id(),
            scope.display(),
            project.display()
        ),
        REPO_TTL,
        Instant::now(),
        discover,
    )
}

pub(super) fn forget_repos() {
    REPOS.clear();
}

/// Lists a provider that works through the repositories of the open
/// projects. `todos` is asked instead when "assigned to me" is the provider's
/// to-do list across repositories.
pub(super) fn list_by_repo(
    provider: Provider,
    request: &ListRequest,
    discover: impl FnMut(&Path) -> Option<Vec<String>>,
    mut fetch: impl FnMut(&Path, &str, &str) -> Result<Vec<Item>, String>,
    mut todos: impl FnMut(&str) -> Result<Vec<Item>, String>,
) -> Result<Listing, String> {
    if request.state.filters.assigned_to_me && provider.lists_todos() {
        let checkouts = repo_checkouts(request.projects, request.cwd, discover);
        let mut items = Vec::new();
        let mut capped = false;
        for kind in ["issue", "pr"] {
            let rows = todos(kind)?;
            capped |= rows.len() as u32 >= request.limit;
            for mut item in rows {
                item.provider = provider;
                item.project_path = checkout_of(&item.repo, &checkouts)
                    .map(|project| project.to_string_lossy().into_owned())
                    .unwrap_or_default();
                items.push(item);
            }
        }
        return Ok(Listing {
            items,
            options: vec![],
            partial: vec![],
            capped,
        });
    }
    let hidden: std::collections::HashSet<String> = request
        .state
        .filters
        .hidden_projects
        .iter()
        .map(|project| crate::util::paths::path_key(project))
        .collect();
    let visible_projects: Vec<PathBuf> = request
        .projects
        .iter()
        .filter(|project| {
            !hidden.contains(&crate::util::paths::path_key(&project.to_string_lossy()))
        })
        .cloned()
        .collect();
    let checkouts = repo_checkouts(&visible_projects, request.cwd, discover);
    let mut items = Vec::new();
    let mut partial = Vec::new();
    let mut capped = false;
    let mut succeeded = 0usize;
    for (project, repo) in checkouts {
        for kind in ["issue", "pr"] {
            let rows = match fetch(project, &repo, kind) {
                Ok(rows) => rows,
                Err(error) => {
                    partial.push(PartialFailure {
                        repo: repo.clone(),
                        kind: kind.into(),
                        error,
                    });
                    continue;
                }
            };
            succeeded += 1;
            capped |= rows.len() as u32 >= request.limit;
            for mut item in rows {
                item.provider = provider;
                item.project_path = project.to_string_lossy().into_owned();
                items.push(item);
            }
        }
    }
    if succeeded == 0 {
        if let Some(failure) = partial.first() {
            return Err(failure.error.clone());
        }
    }
    Ok(Listing {
        items,
        options: vec![],
        partial,
        capped,
    })
}

/// Pairs each repository with one checkout to fetch it through. Several
/// checkouts of the same repository share its rows, so the active checkout
/// goes first and keeps them when the inbox is scoped to it.
fn repo_checkouts<'a>(
    projects: &'a [PathBuf],
    cwd: &Path,
    mut repos: impl FnMut(&Path) -> Option<Vec<String>>,
) -> Vec<(&'a PathBuf, String)> {
    let mut ordered = projects.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|project| project.as_path() != cwd);
    let mut visited = std::collections::HashSet::new();
    let mut checkouts = vec![];
    for project in ordered {
        for repo in repos(project).unwrap_or_default() {
            if visited.insert(repo.to_lowercase()) {
                checkouts.push((project, repo));
            }
        }
    }
    checkouts
}

/// The local checkout of an item's repository, for items listed across
/// repositories (to-dos). An Azure Boards item names only its project, so it
/// belongs to the first checkout in that project.
fn checkout_of<'a>(repo: &str, checkouts: &[(&'a PathBuf, String)]) -> Option<&'a PathBuf> {
    let repo = repo.trim();
    if repo.is_empty() {
        return None;
    }
    checkouts
        .iter()
        .find(|(_, known)| known.eq_ignore_ascii_case(repo))
        .or_else(|| {
            (!repo.contains('/')).then(|| {
                checkouts.iter().find(|(_, known)| {
                    known
                        .split_once('/')
                        .is_some_and(|(project, _)| project.eq_ignore_ascii_case(repo))
                })
            })?
        })
        .map(|(project, _)| *project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_wins_and_a_missing_host_is_none() {
        let config =
            "remote.fork.url git@host:me/app.git\nremote.origin.url git@host:team/app.git\n";
        let parse = |remote: &str| remote.split(':').nth(1).map(|path| path.to_string());
        assert_eq!(pick_remote(config, parse).as_deref(), Some("team/app.git"));
        assert_eq!(pick_remote(config, |_| None), None);
        assert_eq!(
            pick_remote("remote.fork.url git@host:me/app.git\n", parse).as_deref(),
            Some("me/app.git")
        );
    }

    #[test]
    fn config_files_are_private_and_deleting_a_missing_one_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let file = ConfigFile::new(dir.path(), "x-config.json");
        assert_eq!(file.read::<Vec<i32>>("bad").unwrap(), None);
        file.write(&vec![1, 2]).unwrap();
        assert_eq!(file.read::<Vec<i32>>("bad").unwrap(), Some(vec![1, 2]));
        file.write_text("not json").unwrap();
        assert_eq!(file.read::<Vec<i32>>("bad").unwrap_err(), "bad");
        file.delete().unwrap();
        file.delete().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.write_text("secret").unwrap();
            assert_eq!(
                std::fs::metadata(file.path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_discovered_answer_is_asked_once_until_it_expires() {
        let cache = Ttl::<Vec<String>>::new();
        let start = Instant::now();
        let asked = std::cell::Cell::new(0);
        let ask = |at: Instant| {
            cache
                .get_or_try_insert("k", Duration::from_secs(60), at, || {
                    asked.set(asked.get() + 1);
                    Ok(vec!["acme/app".to_string()])
                })
                .unwrap()
        };
        ask(start);
        ask(start + Duration::from_secs(59));
        assert_eq!(asked.get(), 1);
        ask(start + Duration::from_secs(61));
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn a_failed_discovery_is_asked_again() {
        let cache = Ttl::<Vec<String>>::new();
        let now = Instant::now();
        assert!(cache
            .get_or_try_insert("k", Duration::from_secs(60), now, || Err("offline".into()))
            .is_err());
        let found = cache
            .get_or_try_insert("k", Duration::from_secs(60), now, || Ok(vec!["a/b".into()]))
            .unwrap();
        assert_eq!(found, ["a/b"]);
    }

    #[test]
    fn items_listed_across_repositories_find_their_checkout() {
        let app = PathBuf::from("/work/app");
        let site = PathBuf::from("/work/site");
        let checkouts = [
            (&app, "Team/App".to_string()),
            (&site, "Team/Site".to_string()),
        ];
        assert_eq!(checkout_of("team/site", &checkouts), Some(&site));
        assert_eq!(checkout_of("Team", &checkouts), Some(&app), "a Boards item");
        assert_eq!(checkout_of("Other/App", &checkouts), None);
        assert_eq!(checkout_of("", &checkouts), None);
    }

    #[test]
    fn two_checkouts_of_one_repository_fetch_it_through_the_active_one() {
        let first = PathBuf::from("/work/app");
        let second = PathBuf::from("/work/app-review");
        let other = PathBuf::from("/work/site");
        let projects = [first.clone(), second.clone(), other.clone()];
        let repos = |project: &Path| {
            Some(vec![if project == other {
                "acme/site".to_string()
            } else {
                "Acme/App".to_string()
            }])
        };
        for (cwd, owner) in [(&first, &first), (&second, &second), (&other, &first)] {
            let checkouts = repo_checkouts(&projects, cwd, repos);
            assert_eq!(checkouts.len(), 2, "each repository is fetched once");
            assert!(
                checkouts
                    .iter()
                    .any(|(project, repo)| *project == owner && repo == "Acme/App"),
                "from {cwd:?}: {checkouts:?}"
            );
        }
    }

    #[test]
    fn list_by_repo_skips_hidden_projects() {
        let active = PathBuf::from("/work/app");
        let hidden = PathBuf::from("/work/other");
        let projects = [active.clone(), hidden.clone()];
        let mut state = ViewState::default();
        state.scope_to(&projects, &active);
        let request = ListRequest {
            projects: &projects,
            cwd: &active,
            state: &state,
            limit: 40,
        };
        let mut discovered = Vec::new();
        let mut fetched = Vec::new();
        let listing = list_by_repo(
            Provider::GitHub,
            &request,
            |project| {
                discovered.push(project.to_path_buf());
                Some(vec![format!(
                    "acme/{}",
                    project.file_name().unwrap().to_string_lossy()
                )])
            },
            |_, repo, kind| {
                fetched.push((repo.to_string(), kind.to_string()));
                Ok(vec![])
            },
            |_| Ok(vec![]),
        )
        .unwrap();
        assert!(listing.items.is_empty());
        assert_eq!(discovered, vec![active]);
        assert_eq!(
            fetched,
            vec![
                ("acme/app".to_string(), "issue".to_string()),
                ("acme/app".to_string(), "pr".to_string()),
            ]
        );
    }

    fn rows(repo: &str, kind: &str, count: i64) -> Vec<Item> {
        (1..=count)
            .map(|number| Item {
                provider: Provider::GitHub,
                repo: repo.into(),
                kind: kind.into(),
                number,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn a_failing_repository_keeps_the_rest_of_its_provider() {
        let project = PathBuf::from("/work/app");
        let projects = [project.clone()];
        let state = ViewState::default();
        let request = ListRequest {
            projects: &projects,
            cwd: &project,
            state: &state,
            limit: 100,
        };
        let listing = list_by_repo(
            Provider::GitHub,
            &request,
            |_| Some(vec!["acme/app".into(), "acme/upstream".into()]),
            |_, repo, kind| {
                if repo == "acme/upstream" && kind == "issue" {
                    Err("the repository has disabled issues".into())
                } else {
                    Ok(rows(repo, kind, 2))
                }
            },
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(listing.items.len(), 6, "every other request still counts");
        assert_eq!(
            listing.partial,
            vec![PartialFailure {
                repo: "acme/upstream".into(),
                kind: "issue".into(),
                error: "the repository has disabled issues".into(),
            }]
        );
        assert!(!listing.capped);
        assert!(listing
            .items
            .iter()
            .all(|item| item.project_path == "/work/app"));
    }

    #[test]
    fn a_provider_where_every_request_fails_is_an_error() {
        let project = PathBuf::from("/work/app");
        let projects = [project.clone()];
        let state = ViewState::default();
        let request = ListRequest {
            projects: &projects,
            cwd: &project,
            state: &state,
            limit: 100,
        };
        let error = list_by_repo(
            Provider::GitHub,
            &request,
            |_| Some(vec!["acme/app".into()]),
            |_, _, _| Err("rate limited".into()),
            |_| Ok(vec![]),
        )
        .err()
        .unwrap();
        assert_eq!(error, "rate limited");
    }

    #[test]
    fn a_full_request_marks_the_provider_as_capped() {
        let project = PathBuf::from("/work/app");
        let projects = [project.clone()];
        let state = ViewState::default();
        let full = list_by_repo(
            Provider::GitHub,
            &ListRequest {
                projects: &projects,
                cwd: &project,
                state: &state,
                limit: 3,
            },
            |_| Some(vec!["acme/app".into()]),
            |_, repo, kind| Ok(rows(repo, kind, if kind == "pr" { 3 } else { 1 })),
            |_| Ok(vec![]),
        )
        .unwrap();
        assert!(full.capped, "the pull request list filled the limit");

        let short = list_by_repo(
            Provider::GitHub,
            &ListRequest {
                projects: &projects,
                cwd: &project,
                state: &state,
                limit: 4,
            },
            |_| Some(vec!["acme/app".into()]),
            |_, repo, kind| Ok(rows(repo, kind, if kind == "pr" { 3 } else { 1 })),
            |_| Ok(vec![]),
        )
        .unwrap();
        assert!(!short.capped, "everything fit under the limit");
    }
}
