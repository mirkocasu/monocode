//! The process-wide services, installed in one declared order before the window
//! opens. Core modules read some of them through globals; nothing else sets
//! those globals, so the order below is the whole initialization story.
use crate::{
    particle_text::GlyphRaster,
    settings::Preferences,
    store::{Database, locked},
    workspace::Workspace,
};
use gpui::{App, Global};
use monocode_core::{remote::Connections, store::SessionSidebarMetadata};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Services {
    pub remote: Arc<Connections>,
}

/// Where the app keeps its own files (sounds, project images, backgrounds).
struct DataDir(PathBuf);
impl Global for DataDir {}

/// The folder next to the selected database, so a release database keeps its
/// files with the desktop app's data and `--db` moves them along.
pub(crate) fn data_dir(cx: &App) -> PathBuf {
    cx.try_global::<DataDir>()
        .map(|dir| dir.0.clone())
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("monocode-data-{}", std::process::id()))
        })
}

/// The services core reads before any window exists: checkpoints, the Devin
/// config folder, CLI path overrides and the live provider switches.
pub(crate) fn start_core(data_dir: &Path, prefs: &Preferences) {
    monocode_core::checkpoint::init(data_dir.join("checkpoints"));
    monocode_core::provider::set_data_dir(data_dir.to_path_buf());
    monocode_core::cli::configure(&prefs.binary_paths);
    reconfigure(prefs);
}

/// The preferences core reads from process globals. CLI paths are not among
/// them: a changed path applies after a restart.
pub(crate) fn reconfigure(prefs: &Preferences) {
    monocode_core::provider::configure_idle_agents(prefs.idle_agents as usize);
    monocode_core::accounts::set_claude_entrypoint(prefs.claude_entrypoint);
}

/// The services that need the running app: what it reaches outside (providers,
/// `git`, the network, real threads; tests stay isolated from all of it), the
/// data folder, the bounded image caches, the shared accounts, the remote
/// transport (shut down on quit), the preferences and the glyph rasterizer.
/// Tests pass no rasterizer and get titles without particles.
pub(crate) fn install(
    store: &Database,
    prefs: &Preferences,
    raster: Option<GlyphRaster>,
    live: bool,
    cx: &mut App,
) -> Services {
    if live {
        crate::outside::go_live(cx);
    }
    let store_dir = store.data_dir().map(Path::to_path_buf);
    if let Some(dir) = &store_dir {
        cx.set_global(DataDir(dir.clone()));
    }
    crate::image_memory::init(cx);
    crate::accounts::install(store.clone(), cx);
    let remote_dir = store_dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("monocode-remote-{}", std::process::id()))
    });
    let remote = Arc::new(Connections::new(remote_dir));
    monocode_core::remote::set_default_connections(remote.clone());
    let quit_remote = remote.clone();
    cx.on_app_quit(move |cx| {
        let remote = quit_remote.clone();
        cx.background_executor().spawn(async move {
            remote.shutdown();
        })
    })
    .detach();
    cx.set_global(prefs.clone());
    if let Some(raster) = raster {
        cx.set_global(raster);
    }
    Services { remote }
}

/// The projects whose sidebar metadata the shell needs at startup.
pub(crate) fn sidebar_metadata(store: &Database, workspace: &Workspace) -> SessionSidebarMetadata {
    let mut projects = workspace.projects().to_vec();
    if !projects.contains(&workspace.project) {
        projects.push(workspace.project.clone());
    }
    locked(store)
        .map(|db| db.session_sidebar_metadata(&projects))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use gpui::{AppContext as _, TestAppContext};
    use monocode_core::store::Store;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "monocode-services-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[gpui::test]
    fn assets_follow_the_selected_database(cx: &mut TestAppContext) {
        let dir = scratch();
        let store = Database::new(Store::open(&dir.join("chosen.db")).unwrap());
        let prefs = Preferences::default();
        cx.update(|cx| {
            install(&store, &prefs, None, false, cx);
            assert_eq!(data_dir(cx), dir);
        });
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn install_provides_everything_a_shell_reads(cx: &mut TestAppContext) {
        let store = Database::new(Store::open(Path::new(":memory:")).unwrap());
        let prefs = Preferences::default();
        cx.update(|cx| {
            install(&store, &prefs, None, false, cx);
            assert!(monocode_core::remote::default_connections().is_ok());
            assert!(crate::accounts::get(cx).is_some());
            let _image_caches = crate::image_memory::images(cx);
            assert!(cx.try_global::<Preferences>().is_some());
            assert!(cx.try_global::<GlyphRaster>().is_none());
        });
    }

    #[gpui::test]
    fn the_shell_keeps_the_workspace_it_receives(cx: &mut TestAppContext) {
        let store = Database::new(Store::open(Path::new(":memory:")).unwrap());
        let mut workspace = Workspace::restore(None, &[], "/work/project");
        workspace.add_project("/carried/over");
        let metadata = sidebar_metadata(&store, &workspace);
        let window = cx.update(|cx| {
            let services = install(&store, &workspace.preferences, None, false, cx);
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new_with_metadata(
                        store,
                        Vec::new(),
                        workspace,
                        metadata,
                        services,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |shell, _, _| {
                assert!(
                    shell
                        .workspace
                        .projects()
                        .iter()
                        .any(|p| p == "/carried/over")
                );
            })
            .unwrap();
    }
}
