//! Settings owns account-scoped model catalogs, even when no chat is open.
use super::SettingsView;
use gpui::{Context, Task};
use monocode_core::{accounts::Profile, catalog, provider::Kind};
use std::path::PathBuf;

pub(in crate::settings) struct Catalog {
    pub profile: Profile,
    pub binary: PathBuf,
    pub generation: u64,
    pub models: Vec<(String, String)>,
    pub loading: bool,
    pub stale: bool,
    pub error: Option<String>,
    pub task: Option<Task<()>>,
}

fn format_models(kind: Kind, models: &[catalog::Model]) -> Vec<(String, String)> {
    models
        .iter()
        .map(|model| {
            (
                model.id.clone(),
                crate::pickers::model_display_name(kind, &model.id, &model.name).to_string(),
            )
        })
        .collect()
}

impl SettingsView {
    pub(super) fn provider_models_for(&self, kind: Kind) -> Vec<(String, String)> {
        if let Some(catalog) = self.providers.models.get(&kind) {
            catalog.models.clone()
        } else {
            self.ctx
                .catalogs
                .get(kind.id())
                .cloned()
                .unwrap_or_default()
        }
    }

    pub(super) fn load_all_provider_models(&mut self, cx: &mut Context<Self>) {
        for kind in Kind::ALL {
            self.load_provider_models(kind, false, cx);
        }
    }

    pub(super) fn load_provider_models(&mut self, kind: Kind, retry: bool, cx: &mut Context<Self>) {
        let Some(binary) = self
            .discovery
            .data
            .binaries
            .iter()
            .find_map(|(k, binary)| (*k == kind).then(|| binary.clone()).flatten())
        else {
            self.providers.models.remove(&kind);
            return;
        };
        let project = if self.providers.scope == "global" {
            ""
        } else {
            &self.providers.scope
        };
        let profile = crate::accounts::get(cx)
            .map(|center| center.read(cx).selected(kind, project))
            .unwrap_or_default();
        let previous = self.providers.models.get(&kind);
        let binary_changed = previous.is_some_and(|p| p.binary != binary);
        let stale = previous.is_some_and(|p| p.stale);
        if !retry
            && !stale
            && previous.is_some_and(|p| p.profile == profile && p.binary == binary)
        {
            return;
        }
        if retry || binary_changed {
            catalog::invalidate(kind, &profile);
        }
        let models = catalog::cached_models_for(kind, &profile)
            .map(|models| format_models(kind, &models))
            .unwrap_or_else(|| {
                if binary_changed {
                    Vec::new()
                } else {
                    self.ctx
                        .catalogs
                        .get(kind.id())
                        .cloned()
                        .unwrap_or_default()
                }
            });
        self.providers.models_generation += 1;
        let generation = self.providers.models_generation;
        self.providers.models.insert(
            kind,
            Catalog {
                profile: profile.clone(),
                binary,
                generation,
                models,
                loading: true,
                stale: false,
                error: None,
                task: None,
            },
        );
        if self.select.open == Some(kind.id()) {
            self.select.open = None;
        }
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        let work = cx.background_executor().spawn(async move {
            outside
                .models(kind, &profile)
                .map(|models| format_models(kind, &models))
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.provider_models_finished(kind, generation, result, cx);
            });
        });
        self.providers.models.get_mut(&kind).unwrap().task = Some(task);
    }

    pub(super) fn provider_models_finished(
        &mut self,
        kind: Kind,
        generation: u64,
        result: Result<Vec<(String, String)>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self
            .providers
            .models
            .get_mut(&kind)
            .filter(|state| state.generation == generation)
        else {
            return;
        };
        state.loading = false;
        state.task = None;
        match result {
            Ok(models) => {
                state.models = models;
                state.error = None;
            }
            Err(error) => state.error = Some(error),
        }
        cx.notify();
    }
}
