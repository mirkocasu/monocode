//! How each project is shown: its name, colour, mascot, logo, theme and
//! background. One model for the app, which every view reads and observes, so
//! an edit reaches the views that are already open.
use gpui::{AnyElement, App, AppContext, Context, Entity, Global};
use monocode_core::project_appearance::ProjectAppearance;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Appearances {
    projects: HashMap<String, ProjectAppearance>,
}

struct Shared(Entity<Appearances>);
impl Global for Shared {}

impl Appearances {
    /// The app's appearances; none until the workspace installs its own.
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        Self::install(HashMap::new(), cx)
    }

    /// Makes `projects` the app's appearances.
    pub(crate) fn install(
        projects: HashMap<String, ProjectAppearance>,
        cx: &mut App,
    ) -> Entity<Self> {
        let entity = cx.new(|_| Self { projects });
        cx.set_global(Shared(entity.clone()));
        entity
    }

    pub(crate) fn all(&self) -> &HashMap<String, ProjectAppearance> {
        &self.projects
    }

    pub(crate) fn get(&self, path: &str) -> Option<&ProjectAppearance> {
        self.projects.get(path)
    }

    /// The project's appearance, or the default one it is drawn with.
    pub(crate) fn of(&self, path: &str) -> ProjectAppearance {
        self.get(path).cloned().unwrap_or_default()
    }

    pub(crate) fn label(&self, path: &str) -> String {
        match self.get(path) {
            Some(appearance) => appearance.label(path),
            None => ProjectAppearance::default().label(path),
        }
    }

    pub(crate) fn mark(&self, path: &str, side: f32) -> AnyElement {
        match self.get(path) {
            Some(appearance) => crate::project_settings::project_icon(appearance, path, side),
            None => {
                crate::project_settings::project_icon(&ProjectAppearance::default(), path, side)
            }
        }
    }

    pub(crate) fn set(
        &mut self,
        path: String,
        mut appearance: ProjectAppearance,
        cx: &mut Context<Self>,
    ) {
        appearance.normalize();
        if self.projects.get(&path) != Some(&appearance) {
            self.projects.insert(path, appearance);
            cx.notify();
        }
    }

    pub(crate) fn remove(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.projects.remove(path).is_some() {
            cx.notify();
        }
    }
}
