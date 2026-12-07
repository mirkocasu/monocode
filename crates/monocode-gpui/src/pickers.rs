// The pickers that open as flyouts beside a menu row: the model flyout and the
// project picker. Each owns a search field; arrows and Enter in it move and
// pick in the list.
use crate::ui::{icon, provider_icon};
use crate::{input, theme::*};
use gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, Hsla, Role,
    SharedString, Stateful, Subscription, Window, div, prelude::*, px,
};
use monocode_core::agent::AccessMode;
use monocode_core::catalog::{self, Model};
use monocode_core::provider::Kind;
use monocode_core::util::paths::basename;
use monocode_core::util::paths::is_remote_path;

/// The display name for a model id; `None` is the provider's default.
pub(crate) fn model_name(kind: Kind, model: Option<&str>) -> SharedString {
    match model {
        Some(id) if !contains_account_id(id) => catalog::builtin_name(id)
            .unwrap_or_else(|| id.to_owned())
            .into(),
        _ => kind.label().into(),
    }
}

/// A Claude model's name without the "Claude " its catalog names start with:
/// the provider is already shown next to it.
pub(crate) fn without_claude(name: &str) -> &str {
    name.strip_prefix("Claude ").unwrap_or(name)
}

/// Account metadata is never a model label, including stale fixture responses.
pub(crate) fn model_display_name(kind: Kind, id: &str, name: &str) -> SharedString {
    if name.trim().is_empty() || contains_account_id(name) {
        model_name(kind, Some(id))
    } else if kind == Kind::Antigravity {
        catalog::builtin_name(name)
            .unwrap_or_else(|| catalog::strip_antigravity_effort(name).to_owned())
            .into()
    } else {
        name.to_owned().into()
    }
}
/// A model's name from a cached catalog, else its friendly fallback.
pub(crate) fn cached_model_name(kind: Kind, id: Option<&str>) -> SharedString {
    id.and_then(|id| catalog::cached_name(kind, id).map(|name| model_display_name(kind, id, &name)))
        .unwrap_or_else(|| model_name(kind, id))
}
/// The pick moves to the front of the six recents, and becomes the provider's
/// last used model for new chats.
pub(crate) fn remember_model(kind: Kind, model: Option<String>, cx: &mut gpui::App) {
    crate::settings::Preferences::update(cx, |prefs| {
        prefs.last_models.insert(kind.id().into(), model.clone());
        let choice = crate::settings::ModelChoice {
            provider: kind.id().into(),
            model,
        };
        prefs.recent_models.retain(|old| {
            if old.provider != choice.provider {
                return true;
            }
            match (old.model.as_deref(), choice.model.as_deref()) {
                (Some(a), Some(b)) => !catalog::same_cached_model(kind, a, b),
                (a, b) => a != b,
            }
        });
        prefs.recent_models.insert(0, choice);
        prefs.recent_models.truncate(6);
    });
}
/// The access mode the last composer pick left as the default for new chats.
pub(crate) fn default_access(cx: &gpui::App) -> AccessMode {
    crate::settings::Preferences::default_access_id_in(cx)
        .map(AccessMode::from_id)
        .unwrap_or_default()
}
pub(crate) fn remember_access(mode: AccessMode, cx: &mut gpui::App) {
    crate::settings::Preferences::update(cx, |prefs| {
        prefs.default_access = Some(mode.id().into());
    });
}
pub(crate) fn preferred_effort(provider: &str, cx: &gpui::App) -> Option<String> {
    crate::settings::Preferences::provider_effort_in(provider, cx)
}
pub(crate) fn effort_name(value: &str) -> String {
    monocode_core::agent::control::effort_label(value)
}
/// The accessible name of a row's favorite star.
fn favorite_label(starred: bool, name: &str) -> String {
    if starred {
        format!("Remove {name} from favorites")
    } else {
        format!("Add {name} to favorites")
    }
}
fn contains_account_id(value: &str) -> bool {
    value.match_indices("account-").any(|(offset, _)| {
        let tail = &value[offset + "account-".len()..];
        let end = tail
            .find(|c: char| !c.is_ascii_hexdigit() && c != '-')
            .unwrap_or(tail.len());
        let token = tail[..end].trim_end_matches('-');
        let canonical = token.len() == 36
            && token.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            });
        (token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())) || canonical
    })
}

#[cfg(test)]
mod model_label_tests {
    use super::*;

    #[test]
    fn every_provider_reads_from_its_table_row_and_an_unknown_one_says_so() {
        for kind in Kind::ALL {
            assert_eq!(model_name(kind, None), kind.label());
            assert_eq!(ModelTab::Harness(kind).label(), kind.label());
        }
        assert_eq!(
            model_name(Kind::from_id("from-a-newer-build"), None),
            "Unknown provider"
        );
        for effort in monocode_core::agent::Effort::ALL {
            assert_eq!(effort_name(effort.id()), effort.label());
        }
        assert_eq!(effort_name("xhigh"), "Extra High");
    }

    #[test]
    fn built_in_names_come_from_the_core_table_for_every_provider() {
        assert_eq!(
            model_name(Kind::Claude, Some("claude-opus-5-5")),
            "Claude Opus 5.5"
        );
        assert_eq!(model_name(Kind::Claude, Some("sonnet")), "Sonnet");
        assert_eq!(model_name(Kind::Grok, Some("grok-4.6")), "Grok 4.6");
        assert_eq!(model_name(Kind::Codex, Some("gpt-6.1-sol")), "GPT-6.1-Sol");
        assert_eq!(model_name(Kind::Codex, Some("unlisted")), "unlisted");
        assert_eq!(without_claude("Claude Sonnet 5"), "Sonnet 5");
        assert_eq!(without_claude("Opus 4.6"), "Opus 4.6");
        assert_eq!(
            model_name(Kind::Antigravity, Some("gemini-4-neon-medium")),
            "Gemini 4 Neon"
        );
        assert_eq!(
            model_display_name(Kind::Antigravity, "gemini-4-neon", "Gemini 4 Neon Medium"),
            "Gemini 4 Neon"
        );
        assert_eq!(
            model_display_name(
                Kind::Antigravity,
                "gemini-4-hydrogen-tiered-xhigh",
                "gemini-4-hydrogen-tiered-xhigh"
            ),
            "Gemini 4 Hydrogen"
        );
    }

    #[gpui::test]
    fn remote_model_availability_comes_from_the_host(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let list = cx.new(|cx| {
                ModelList::new_for(
                    Kind::Codex,
                    None,
                    "remote://env/home/code",
                    Default::default(),
                    cx,
                )
                .hide_providers(vec!["claude".into()])
            });
            list.update(cx, |list, cx| {
                list.remote_providers = Some(vec![Kind::Claude]);
                list.missing = vec![Kind::Codex];
                list.tab = ModelTab::Harness(Kind::Claude);
                assert!(list.hidden.is_empty());
                assert!(list.enabled(Kind::Claude));
                assert!(!list.enabled(Kind::Codex));
                assert!(!list.enabled(Kind::Cursor));
                // Until its host catalog arrives, no local Claude aliases
                // are advertised as available remote models.
                let entries = list.entries(cx);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].id, None);
            });
        });
    }

    #[test]
    fn account_metadata_never_becomes_a_model_label() {
        for id in [
            "account-de37caea9106642f26b59835a2e9aa4f",
            "fixture-account-de37caea-9106-642f-26b5-9835a2e9aa4f",
        ] {
            let label = format!("{id} model");
            assert_eq!(model_name(Kind::Codex, Some(id)).as_ref(), "Codex");
            assert_eq!(
                model_display_name(Kind::Codex, id, &label).as_ref(),
                "Codex"
            );
            assert_eq!(
                model_display_name(Kind::Codex, "gpt-6.1-sol", &label).as_ref(),
                "GPT-6.1-Sol"
            );
        }
        assert_eq!(
            model_display_name(Kind::Codex, "custom-model", "My custom model").as_ref(),
            "My custom model"
        );
        assert_eq!(
            model_name(Kind::Codex, Some("custom-model")).as_ref(),
            "custom-model"
        );
    }

    #[gpui::test]
    fn remembered_favorites_and_recents_keep_provider_identity_and_busy_rules(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let prefs =
                crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                    model_picker_tab: Some("favorites".into()),
                    favorite_models: vec![
                        crate::settings::ModelChoice {
                            provider: "codex".into(),
                            model: Some("gpt-saved".into()),
                        },
                        crate::settings::ModelChoice {
                            provider: "claude".into(),
                            model: Some("opus".into()),
                        },
                    ],
                    recent_models: vec![crate::settings::ModelChoice {
                        provider: "codex".into(),
                        model: Some("gpt-recent".into()),
                    }],
                    ..Default::default()
                });
            cx.set_global(prefs);
            let list = cx.new(|cx| {
                ModelList::new_for(
                    Kind::Codex,
                    Some("gpt-saved".into()),
                    "/work",
                    Default::default(),
                    cx,
                )
                .allow_provider_switch(false)
            });
            let favorites = list.read(cx).entries(cx);
            assert_eq!(favorites.len(), 2);
            assert_eq!(favorites[0].kind, Kind::Codex);
            assert!(favorites[0].enabled);
            assert_eq!(favorites[1].kind, Kind::Claude);
            assert!(!favorites[1].enabled);
            list.update(cx, |list, _| list.tab = ModelTab::Harness(Kind::Codex));
            let rows = list.read(cx).entries(cx);
            assert_eq!(rows[1].id.as_deref(), Some("gpt-recent"));
            assert_eq!(rows[2].id.as_deref(), Some("gpt-saved"));
            assert_eq!(list.read(cx).current_index(cx), 2);
        });
    }

    #[gpui::test]
    fn picker_deduplicates_claude_alias_and_resolved_model_ids(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let prefs =
                crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                    recent_models: vec![
                        crate::settings::ModelChoice {
                            provider: "claude".into(),
                            model: Some("claude-fable-5-2".into()),
                        },
                        crate::settings::ModelChoice {
                            provider: "claude".into(),
                            model: Some("opus".into()),
                        },
                        crate::settings::ModelChoice {
                            provider: "claude".into(),
                            model: Some("fable".into()),
                        },
                    ],
                    ..Default::default()
                });
            cx.set_global(prefs);
            let list = cx.new(|cx| {
                let mut list = ModelList::new_for(
                    Kind::Claude,
                    Some("claude-fable-5-2".into()),
                    "/work",
                    Default::default(),
                    cx,
                );
                list.catalogs = vec![(
                    Kind::Claude,
                    vec![
                        Model {
                            id: "opus".into(),
                            name: "Opus 5.5".into(),
                            alias_target: Some("claude-opus-5-5".into()),
                            efforts: vec!["low".into(), "high".into()],
                            default_effort: Some("high".into()),
                            fast: true,
                            thinking: false,
                            default: false,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        },
                        Model {
                            id: "fable".into(),
                            name: "Fable 5.2".into(),
                            alias_target: Some("claude-fable-5-2".into()),
                            efforts: vec!["medium".into(), "high".into()],
                            default_effort: Some("high".into()),
                            fast: false,
                            thinking: false,
                            default: false,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        },
                        Model {
                            id: "sonnet".into(),
                            name: "Sonnet 5.5".into(),
                            alias_target: Some("claude-sonnet-5-5".into()),
                            efforts: Vec::new(),
                            default_effort: None,
                            fast: false,
                            thinking: false,
                            default: true,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        },
                    ],
                )];
                list
            });
            let list_ref = list.read(cx);
            let rows = list_ref.entries(cx);
            let names: Vec<&str> = rows.iter().map(|r| r.name.as_ref()).collect();
            assert_eq!(names, ["Default", "Fable 5.2", "Opus 5.5", "Sonnet 5.5"]);
            assert_eq!(rows[1].id.as_deref(), Some("fable"));
            assert_eq!(list_ref.current_index(cx), 1);
            assert!(list_ref.row_state(1, &rows[1], cx).current);
            assert_eq!(
                list_ref
                    .catalog_model(Kind::Claude, Some("claude-fable-5-2"))
                    .map(|m| m.name.as_str()),
                Some("Fable 5.2")
            );
        });
    }

    type Picks = std::rc::Rc<std::cell::RefCell<Vec<(&'static str, Option<String>)>>>;

    /// A rendered picker over `project`, with `models` as `kind`'s live catalog.
    fn rendered_picker(
        cx: &mut gpui::TestAppContext,
        kind: Kind,
        project: &str,
        models: &[&str],
    ) -> (gpui::WindowHandle<ModelList>, Picks, Subscription) {
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| ModelList::new_for(kind, None, project, Default::default(), cx))
            })
            .unwrap()
        });
        let picks = Picks::default();
        let output = picks.clone();
        let events = window
            .update(cx, |list, _, cx| {
                list.catalogs = vec![(
                    kind,
                    models
                        .iter()
                        .map(|id| Model {
                            id: (*id).into(),
                            name: (*id).into(),
                            alias_target: None,
                            efforts: Vec::new(),
                            default_effort: None,
                            fast: false,
                            thinking: false,
                            default: false,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        })
                        .collect(),
                )];
                list.remote_providers = list.remote_project.is_some().then(|| vec![kind]);
                cx.notify();
                cx.subscribe(&cx.entity(), move |_, _, picked: &ModelPicked, _| {
                    output.borrow_mut().push((picked.0.id(), picked.1.clone()))
                })
            })
            .unwrap();
        (window, picks, events)
    }
    /// Debug selectors are `'static`; leaking a few test strings is fine.
    fn star(ix: usize) -> &'static str {
        Box::leak(format!("model-star-{ix}").into_boxed_str())
    }
    fn click_star(visual: &mut gpui::VisualTestContext, ix: usize) {
        visual.refresh().unwrap();
        let bounds = visual
            .debug_bounds(star(ix))
            .unwrap_or_else(|| panic!("{} is rendered", star(ix)));
        visual.simulate_click(bounds.center(), Default::default());
        visual.refresh().unwrap();
    }
    fn favorites(cx: &gpui::App) -> Vec<(String, Option<String>)> {
        cx.global::<crate::settings::Preferences>()
            .favorite_models
            .iter()
            .map(|choice| (choice.provider.clone(), choice.model.clone()))
            .collect()
    }

    #[test]
    fn favorite_star_names_say_what_the_click_does() {
        assert_eq!(favorite_label(false, "Fast"), "Add Fast to favorites");
        assert_eq!(favorite_label(true, "Fast"), "Remove Fast from favorites");
    }

    #[gpui::test]
    fn star_toggles_a_favorite_without_picking_the_row(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let (window, picks, _events) =
            rendered_picker(cx, Kind::Codex, "/work", &["example-model"]);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        // Default (0) and the catalog's model (1) both get a star.
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("model-star-0").is_some());
        click_star(visual, 1);
        visual.update(|_, cx| {
            assert_eq!(
                favorites(cx),
                vec![("codex".into(), Some("example-model".into()))]
            )
        });
        assert!(picks.borrow().is_empty(), "the star never picks the row");
        window
            .update(visual, |list, _, cx| {
                assert_eq!(list.current, None);
                assert!(list.favorite(Kind::Codex, Some("example-model"), cx));
                assert!(
                    !cx.global::<crate::settings::Preferences>()
                        .recent_models
                        .iter()
                        .any(|c| c.model.is_some())
                );
                // The Favorites tab now lists it.
                list.tab = ModelTab::Favorites;
                let entries = list.entries(cx);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].id.as_deref(), Some("example-model"));
                assert_eq!(entries[0].kind, Kind::Codex);
                cx.notify();
            })
            .unwrap();
        // Un-starring from the Favorites tab removes it again.
        click_star(visual, 0);
        visual.update(|_, cx| assert!(favorites(cx).is_empty()));
        assert!(picks.borrow().is_empty());
        window
            .update(visual, |list, _, cx| assert!(list.entries(cx).is_empty()))
            .unwrap();
    }

    #[gpui::test]
    fn hovering_a_provider_tab_keeps_the_query_and_clicking_one_clears_it(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let (window, _picks, _events) =
            rendered_picker(cx, Kind::Codex, "/work", &["example-model"]);
        window
            .update(cx, |list, window, cx| {
                list.search
                    .update(cx, |search, cx| search.set_text("exam".into(), cx));
                list.select_tab(ModelTab::Favorites, true, false, window, cx);
                assert!(list.tab == ModelTab::Favorites);
                assert_eq!(list.search.read(cx).text().as_ref(), "exam");
                assert_eq!(
                    crate::settings::Preferences::picker_tab_in(cx),
                    None,
                    "hovering a tab stays picker-local"
                );
                list.select_tab(ModelTab::Harness(Kind::Codex), false, true, window, cx);
                assert_eq!(list.search.read(cx).text().as_ref(), "");
                assert_eq!(
                    crate::settings::Preferences::picker_tab_in(cx),
                    Some("codex"),
                    "clicking a tab persists it"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn picking_the_option_still_picks_and_leaves_favorites_alone(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let (window, picks, _events) =
            rendered_picker(cx, Kind::Codex, "/work", &["example-model"]);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        // The option sits left of its star, so aim at the row's left edge.
        let star = visual.debug_bounds("model-star-1").unwrap();
        visual.simulate_click(
            gpui::point(star.left() - gpui::px(80.), star.center().y),
            Default::default(),
        );
        assert_eq!(
            *picks.borrow(),
            vec![("codex", Some("example-model".to_owned()))]
        );
        visual.update(|_, cx| assert!(favorites(cx).is_empty()));
    }

    #[gpui::test]
    fn every_favorite_row_has_a_star(cx: &mut gpui::TestAppContext) {
        let prefs = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
            favorite_models: vec![
                crate::settings::ModelChoice {
                    provider: "codex".into(),
                    model: Some("example-model".into()),
                },
                crate::settings::ModelChoice {
                    provider: "claude".into(),
                    model: None,
                },
            ],
            ..Default::default()
        });
        cx.update(|cx| cx.set_global(prefs));
        let (window, _picks, _events) = rendered_picker(cx, Kind::Codex, "/work", &[]);
        window
            .update(cx, |list, _, cx| {
                list.tab = ModelTab::Favorites;
                assert_eq!(list.entries(cx).len(), 2);
                cx.notify();
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds(star(0)).is_some());
        assert!(visual.debug_bounds(star(1)).is_some());
        assert!(visual.debug_bounds(star(2)).is_none());
    }

    #[gpui::test]
    fn remote_prefixed_model_is_favorited_and_picked_by_its_full_id(cx: &mut gpui::TestAppContext) {
        const REMOTE: &str = "hermes:example-vendor:example-model";
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let (window, picks, _events) =
            rendered_picker(cx, Kind::Hermes, "remote://env/home/code", &[REMOTE]);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        // Default (0), then the host's model (1).
        click_star(visual, 1);
        visual.update(|_, cx| {
            assert_eq!(favorites(cx), vec![("hermes".into(), Some(REMOTE.into()))])
        });
        window
            .update(visual, |list, _, cx| {
                list.tab = ModelTab::Favorites;
                let entries = list.entries(cx);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].kind, Kind::Hermes);
                assert_eq!(entries[0].id.as_deref(), Some(REMOTE));
                assert!(entries[0].enabled);
                list.pick(0, cx);
                cx.notify();
            })
            .unwrap();
        assert_eq!(*picks.borrow(), vec![("hermes", Some(REMOTE.to_owned()))]);
        // Toggling again from the Favorites row removes it.
        click_star(visual, 0);
        visual.update(|_, cx| assert!(favorites(cx).is_empty()));
        window
            .update(visual, |list, _, cx| {
                assert!(list.entries(cx).is_empty());
                assert!(!list.favorite(Kind::Hermes, Some(REMOTE), cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_rail_lists_only_installed_providers_from_the_first_frame(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            remember_missing_providers(vec![Kind::Pi, Kind::Devin], cx);
            let list = cx.new(|cx| {
                ModelList::new_for(Kind::Claude, None, "/work", Default::default(), cx)
                    .hide_providers(vec!["cursor".into()])
            });
            list.update(cx, |list, _| {
                assert!(list.listed(Kind::Claude));
                assert!(list.listed(Kind::Codex));
                assert!(!list.listed(Kind::Pi), "an uninstalled CLI never shows");
                assert!(!list.listed(Kind::Devin));
                assert!(!list.listed(Kind::Cursor), "hidden in Settings");
                // Before any probe has answered, only the session's provider
                // shows, so the rail grows rather than dropping tabs.
                list.probed = false;
                assert!(list.listed(Kind::Claude));
                assert!(!list.listed(Kind::Codex));
            });
        });
    }

    #[gpui::test]
    fn a_remote_projects_tabs_come_from_its_host(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            // This machine lacks Claude; the remote host has it.
            remember_missing_providers(vec![Kind::Claude, Kind::Pi], cx);
            let list = cx.new(|cx| {
                ModelList::new_for(
                    Kind::Codex,
                    None,
                    "remote://env/home/code",
                    Default::default(),
                    cx,
                )
                .quick(cx)
            });
            list.update(cx, |list, _| {
                assert!(list.missing.is_empty(), "local installs don't apply");
                // Before the host answers, only the session's provider shows.
                assert!(list.listed(Kind::Codex));
                assert!(!list.listed(Kind::Claude));
                list.remote_providers = Some(vec![Kind::Claude, Kind::Pi]);
                assert!(list.listed(Kind::Claude));
                assert!(list.listed(Kind::Pi));
                assert!(!list.listed(Kind::Cursor));
            });
        });
    }

    #[gpui::test]
    fn a_pick_becomes_the_providers_last_model(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::settings::Preferences::default());
            remember_model(Kind::Claude, Some("sonnet".into()), cx);
            remember_model(Kind::Codex, Some("gpt-mini".into()), cx);
            remember_model(Kind::Claude, None, cx);
            let prefs = cx.global::<crate::settings::Preferences>();
            assert_eq!(prefs.last_models.get("claude"), Some(&None));
            assert_eq!(
                prefs.model_for_new_chat("codex", "/work").as_deref(),
                Some("gpt-mini")
            );
        });
    }

    #[gpui::test]
    fn hidden_models_leave_the_picker_until_searched(cx: &mut gpui::TestAppContext) {
        let model = |id: &str| Model {
            id: id.into(),
            name: id.into(),
            alias_target: None,
            efforts: Vec::new(),
            default_effort: None,
            fast: false,
            thinking: false,
            default: false,
            tiers: Vec::new(),
            controls: Vec::new(),
        };
        let choice = |id: &str| crate::settings::ModelChoice {
            provider: "codex".into(),
            model: Some(id.into()),
        };
        cx.update(|cx| {
            let mut prefs = crate::settings::Preferences::default();
            prefs.hidden_models = vec![choice("gpt-global"), choice("gpt-current")];
            prefs
                .project_hidden_models
                .insert("/work".into(), vec![choice("gpt-project")]);
            cx.set_global(prefs);
            let list = cx.new(|cx| {
                ModelList::new_for(
                    Kind::Codex,
                    Some("gpt-current".into()),
                    "/work",
                    Default::default(),
                    cx,
                )
            });
            list.update(cx, |list, _| {
                list.catalogs = vec![(
                    Kind::Codex,
                    ["gpt-global", "gpt-project", "gpt-shown", "gpt-current"]
                        .map(model)
                        .to_vec(),
                )];
            });
            let ids = |list: &Entity<ModelList>, cx: &gpui::App| {
                list.read(cx)
                    .entries(cx)
                    .into_iter()
                    .map(|e| (e.id, e.hidden))
                    .collect::<Vec<_>>()
            };
            // The session's own model stays even though it is hidden.
            assert_eq!(
                ids(&list, cx),
                [
                    (None, false),
                    (Some("gpt-shown".into()), false),
                    (Some("gpt-current".into()), true),
                ]
            );
            // A search reveals hidden matches after the visible ones.
            let search = list.read(cx).search.clone();
            search.update(cx, |input, cx| input.set_text("gpt".into(), cx));
            assert_eq!(
                ids(&list, cx),
                [
                    (Some("gpt-shown".into()), false),
                    (Some("gpt-current".into()), true),
                    (Some("gpt-global".into()), true),
                    (Some("gpt-project".into()), true),
                ]
            );
        });
    }

    #[gpui::test]
    fn hidden_claude_alias_matches_resolved_catalog_entry(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut prefs = crate::settings::Preferences::default();
            prefs.hidden_models = vec![crate::settings::ModelChoice {
                provider: "claude".into(),
                model: Some("claude-fable-5-2".into()),
            }];
            cx.set_global(prefs);
            let list = cx.new(|cx| {
                let mut list = ModelList::new_for(
                    Kind::Claude,
                    Some("sonnet".into()),
                    "/work",
                    Default::default(),
                    cx,
                );
                list.catalogs = vec![(
                    Kind::Claude,
                    vec![
                        Model {
                            id: "fable".into(),
                            name: "Fable 5.2".into(),
                            alias_target: Some("claude-fable-5-2".into()),
                            efforts: Vec::new(),
                            default_effort: None,
                            fast: false,
                            thinking: false,
                            default: false,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        },
                        Model {
                            id: "sonnet".into(),
                            name: "Sonnet 5.5".into(),
                            alias_target: Some("claude-sonnet-5-5".into()),
                            efforts: Vec::new(),
                            default_effort: None,
                            fast: false,
                            thinking: false,
                            default: true,
                            tiers: Vec::new(),
                            controls: Vec::new(),
                        },
                    ],
                )];
                list
            });
            let visible: Vec<_> = list
                .read(cx)
                .entries(cx)
                .into_iter()
                .map(|e| (e.id, e.hidden))
                .collect();
            assert_eq!(visible, [(None, false), (Some("sonnet".into()), false)]);
            let search = list.read(cx).search.clone();
            search.update(cx, |input, cx| input.set_text("fable".into(), cx));
            let found: Vec<_> = list
                .read(cx)
                .entries(cx)
                .into_iter()
                .map(|e| (e.id, e.hidden))
                .collect();
            assert_eq!(found, [(Some("fable".into()), true)]);
        });
    }

    #[gpui::test]
    fn saved_claude_family_alias_deduplicates_with_concrete_catalog_entry(
        cx: &mut gpui::TestAppContext,
    ) {
        let model = |id: &str, name: &str, alias_target: Option<&str>| Model {
            id: id.into(),
            name: name.into(),
            alias_target: alias_target.map(Into::into),
            efforts: Vec::new(),
            default_effort: None,
            fast: false,
            thinking: false,
            default: false,
            tiers: Vec::new(),
            controls: Vec::new(),
        };
        cx.update(|cx| {
            let mut prefs = crate::settings::Preferences::default();
            prefs.recent_models = vec![
                crate::settings::ModelChoice {
                    provider: "claude".into(),
                    model: Some("fable".into()),
                },
                crate::settings::ModelChoice {
                    provider: "claude".into(),
                    model: Some("opus".into()),
                },
            ];
            cx.set_global(prefs);
            let list = cx.new(|cx| {
                let mut list = ModelList::new_for(
                    Kind::Claude,
                    Some("fable".into()),
                    "/work",
                    Default::default(),
                    cx,
                );
                list.catalogs = vec![(
                    Kind::Claude,
                    vec![
                        model("opus", "Opus 5.5", Some("claude-opus-5-5")),
                        model("claude-fable-5-2", "Fable 5.2", Some("fable")),
                        model("sonnet", "Sonnet 5.5", Some("claude-sonnet-5-5")),
                        model("haiku", "Haiku 5.5", Some("claude-haiku-5-5")),
                    ],
                )];
                list
            });
            let entries = list.read(cx).entries(cx);
            let names: Vec<_> = entries.iter().map(|e| e.name.as_ref()).collect();
            assert_eq!(
                names,
                [
                    "Default",
                    "Fable 5.2",
                    "Opus 5.5",
                    "Sonnet 5.5",
                    "Haiku 5.5"
                ]
            );
            assert_eq!(list.read(cx).current_index(cx), 1);
            assert_eq!(entries[1].id.as_deref(), Some("claude-fable-5-2"));
        });
    }
}

fn search_field<T: 'static>(
    label: &'static str,
    placeholder: &'static str,
    placeholder_alpha: f32,
    cx: &mut Context<T>,
) -> Entity<input::Input> {
    cx.new(|cx| input::Input::field(label, placeholder, content(placeholder_alpha), cx))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelTab {
    Favorites,
    Harness(Kind),
}

struct ModelEntry {
    kind: Kind,
    id: Option<String>,
    name: SharedString,
    enabled: bool,
    /// Hidden in Settings; listed only while a search names it.
    hidden: bool,
}

struct RowState {
    highlighted: bool,
    current: bool,
    starred: bool,
    favorite_target: (Kind, Option<String>),
}

impl ModelTab {
    fn pref_id(self) -> &'static str {
        match self {
            Self::Favorites => "favorites",
            Self::Harness(kind) => kind.id(),
        }
    }
    fn from_pref(tab: &str, fallback: Kind) -> Self {
        if tab == "favorites" {
            Self::Favorites
        } else {
            Self::Harness(Kind::parse(tab).unwrap_or(fallback))
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Favorites => "Favorites",
            Self::Harness(kind) => kind.label(),
        }
    }
    /// The tab's glyph in `ink`; `hover_group` brightens the star with the
    /// group it belongs to.
    fn glyph(
        self,
        selected: bool,
        side: f32,
        ink: Hsla,
        hover_group: Option<SharedString>,
    ) -> AnyElement {
        match self {
            Self::Favorites => {
                let star =
                    icon(if selected { "star-filled" } else { "star" }, side).text_color(ink);
                match hover_group {
                    Some(group) => star
                        .group_hover(group, |s| s.text_color(content(1.)))
                        .into_any_element(),
                    None => star.into_any_element(),
                }
            }
            Self::Harness(kind) => provider_icon(kind.id(), side).into_any_element(),
        }
    }
}

/// The model the next turn uses; `None` is the provider's default.
pub(crate) struct ModelPicked(pub Kind, pub Option<String>);

/// The provider CLIs that were missing when last probed, so a picker's rail
/// is settled from its first frame instead of dropping providers under the
/// cursor.
struct MissingProviders(Vec<Kind>);
impl gpui::Global for MissingProviders {}

/// Which provider CLIs aren't installed. Probes paths; call off the main thread.
pub(crate) fn missing_providers_with(outside: &dyn crate::outside::Outside) -> Vec<Kind> {
    Kind::ALL
        .into_iter()
        .filter(|kind| outside.binary(*kind).is_none())
        .collect()
}

pub(crate) fn remember_missing_providers(missing: Vec<Kind>, cx: &mut gpui::App) {
    cx.set_global(MissingProviders(missing));
}

/// The model flyout: providers down a rail on the left, a search field over the
/// selected provider's models on the right. Switching providers is available
/// between turns.
pub(crate) struct ModelList {
    provider: Kind,
    project: String,
    remote_project: Option<String>,
    remote_providers: Option<Vec<Kind>>,
    current: Option<String>,
    profiles: std::collections::HashMap<Kind, monocode_core::accounts::Profile>,
    catalogs: Vec<(Kind, Vec<Model>)>,
    errors: Vec<(Kind, String)>,
    loading: Vec<Kind>,
    missing: Vec<Kind>,
    /// Whether `missing` is known yet. Until then the rail lists only the
    /// session's provider.
    probed: bool,
    switch_allowed: bool,
    hidden: Vec<String>,
    /// Providers as tabs above the search and list.
    quick: bool,
    tab: ModelTab,
    tab_dirty: bool,
    highlighted: usize,
    search: Entity<input::Input>,
    _changed: Subscription,
}
impl EventEmitter<ModelPicked> for ModelList {}
impl ModelList {
    pub(crate) fn new_for(
        provider: Kind,
        current: Option<String>,
        project: &str,
        profile: monocode_core::accounts::Profile,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut profiles = crate::accounts::get(cx)
            .map(|center| {
                Kind::ALL
                    .into_iter()
                    .map(|kind| (kind, center.read(cx).selected(kind, project)))
                    .collect::<std::collections::HashMap<_, _>>()
            })
            .unwrap_or_default();
        profiles.insert(provider, profile);
        let search = search_field("Search models", "Search models", 0.4, cx);
        let changed = cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
            this.highlighted = this.current_index(cx);
            cx.notify();
        });
        let mut list = Self {
            provider,
            project: project.to_owned(),
            remote_project: monocode_core::util::paths::parse_remote_path(project)
                .map(|_| project.to_owned()),
            remote_providers: None,
            current,
            profiles,
            catalogs: Vec::new(),
            errors: Vec::new(),
            loading: Vec::new(),
            missing: Vec::new(),
            probed: false,
            switch_allowed: true,
            hidden: Vec::new(),
            quick: false,
            tab: crate::settings::Preferences::picker_tab_in(cx)
                .map(|tab| ModelTab::from_pref(tab, provider))
                .unwrap_or(ModelTab::Harness(provider)),
            tab_dirty: false,
            highlighted: 0,
            search,
            _changed: changed,
        };
        cx.on_release(|this, cx| this.persist_tab(cx)).detach();
        // A remote host's providers come from its catalog, not this machine.
        if list.remote_project.is_none()
            && let Some(MissingProviders(missing)) = cx.try_global::<MissingProviders>()
        {
            list.missing = missing.clone();
            list.probed = true;
        }
        let mut should_discover = true;
        let mut silent_refresh = false;
        if let Some(project) = list.remote_project.clone()
            && let Some((catalog, stale)) = catalog::cached_full_remote_catalog(&project)
        {
            let has_errors = !catalog.errors.is_empty();
            list.apply_remote_catalog(catalog);
            should_discover = false;
            silent_refresh = stale || has_errors;
        }
        list.highlighted = list.current_index(cx);
        list.probe_installed(cx);
        if should_discover {
            list.discover(
                match list.tab {
                    ModelTab::Harness(kind) => kind,
                    ModelTab::Favorites => provider,
                },
                cx,
            );
        } else if silent_refresh {
            list.refresh_remote_catalog_silent(cx);
        }
        list
    }
    pub(crate) fn hide_providers(mut self, hidden: Vec<String>) -> Self {
        if self.remote_project.is_some() {
            return self;
        }
        if let ModelTab::Harness(kind) = self.tab
            && kind != self.provider
            && hidden.iter().any(|id| id == kind.id())
        {
            self.tab = ModelTab::Favorites;
        }
        self.hidden = hidden;
        self
    }
    /// The quick composer's inline selector: providers in a row of tabs,
    /// a favorite star on every model, and no hover-to-switch.
    pub(crate) fn quick(mut self, cx: &mut Context<Self>) -> Self {
        self.quick = true;
        self.search.update(cx, |search, cx| {
            search.set_placeholder("Search models…", cx)
        });
        self
    }
    /// Follow a pick made through this list, keeping it open.
    pub(crate) fn set_current(
        &mut self,
        kind: Kind,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.provider = kind;
        self.current = model;
        cx.notify();
    }
    /// The live catalog entry behind a choice, once discovery has run.
    pub(crate) fn catalog_model(&self, kind: Kind, id: Option<&str>) -> Option<&Model> {
        let models = &self.catalogs.iter().find(|(k, _)| *k == kind)?.1;
        catalog::find_model(models, kind, id)
    }
    fn canonical_id(&self, kind: Kind, id: Option<&str>) -> Option<String> {
        let id = id?;
        Some(
            self.catalog_model(kind, Some(id))
                .map(|model| model.id.clone())
                .unwrap_or_else(|| id.to_owned()),
        )
    }
    fn same_choice(&self, kind: Kind, left: Option<&str>, right: Option<&str>) -> bool {
        match (left, right) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a == b
                    || self.canonical_id(kind, Some(a)) == self.canonical_id(kind, Some(b))
                    || catalog::same_cached_model(kind, a, b)
            }
            _ => false,
        }
    }
    fn favorite(&self, kind: Kind, id: Option<&str>, cx: &gpui::App) -> bool {
        crate::settings::Preferences::favorites_in(cx)
            .iter()
            .any(|c| c.provider == kind.id() && self.same_choice(kind, c.model.as_deref(), id))
    }
    fn toggle_favorite(&mut self, kind: Kind, id: Option<String>, cx: &mut Context<Self>) {
        let canonical = self.canonical_id(kind, id.as_deref());
        let matching: Vec<_> = crate::settings::Preferences::favorites_in(cx)
            .iter()
            .filter(|c| {
                c.provider == kind.id()
                    && self.same_choice(kind, c.model.as_deref(), canonical.as_deref())
            })
            .cloned()
            .collect();
        if crate::settings::Preferences::update(cx, |prefs| {
            let before = prefs.favorite_models.len();
            prefs.favorite_models.retain(|c| !matching.contains(c));
            if prefs.favorite_models.len() == before {
                prefs.favorite_models.push(crate::settings::ModelChoice {
                    provider: kind.id().into(),
                    model: canonical,
                });
            }
        }) {
            cx.notify();
        }
    }
    pub(crate) fn allow_provider_switch(mut self, allowed: bool) -> Self {
        self.switch_allowed = allowed;
        self
    }
    /// Hide providers whose CLI isn't installed. The last probe's answer
    /// settles the rail from the first frame; this probe refreshes it. The
    /// session's own provider always stays.
    fn probe_installed(&mut self, cx: &mut Context<Self>) {
        if self.remote_project.is_some() {
            return;
        }
        let Some(outside) = crate::outside::get(cx) else {
            self.probed = true;
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { missing_providers_with(outside.as_ref()) });
        cx.spawn(async move |this, cx| {
            let missing = work.await;
            let _ = this.update(cx, |this, cx| {
                remember_missing_providers(missing.clone(), cx);
                this.missing = missing;
                this.probed = true;
                if let ModelTab::Harness(selected) = this.tab
                    && selected != this.provider
                    && this.missing.contains(&selected)
                {
                    this.tab = ModelTab::Harness(this.provider);
                }
                if this.query(cx).is_empty() {
                    this.highlighted = this.current_index(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn apply_remote_catalog(&mut self, catalog: catalog::RemoteCatalog) {
        self.missing = Kind::ALL
            .into_iter()
            .filter(|kind| !catalog.providers.contains(kind))
            .collect();
        self.remote_providers = Some(catalog.providers);
        self.catalogs = catalog.models.into_iter().collect();
        self.errors = catalog.errors.into_iter().collect();
        if let ModelTab::Harness(selected) = self.tab
            && self.missing.contains(&selected)
            && selected != self.provider
        {
            self.tab = ModelTab::Harness(self.provider);
        }
    }
    fn refresh_remote_catalog_silent(&mut self, cx: &mut Context<Self>) {
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        let Some(project) = self.remote_project.clone() else {
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { outside.remote_catalog(&project) });
        cx.spawn(async move |this, cx| {
            if let Ok(catalog) = work.await {
                let _ = this.update(cx, |this, cx| {
                    let query_empty = this.query(cx).is_empty();
                    let prev_selected = (!query_empty)
                        .then(|| {
                            this.entries(cx)
                                .get(this.highlighted)
                                .map(|entry| (entry.kind, entry.id.clone()))
                        })
                        .flatten();
                    this.apply_remote_catalog(catalog);
                    if query_empty {
                        this.highlighted = this.current_index(cx);
                    } else {
                        let entries = this.entries(cx);
                        this.highlighted = prev_selected
                            .and_then(|(kind, id)| {
                                entries.iter().position(|entry| {
                                    entry.kind == kind
                                        && this.same_choice(
                                            kind,
                                            entry.id.as_deref(),
                                            id.as_deref(),
                                        )
                                })
                            })
                            .unwrap_or_else(|| {
                                this.highlighted.min(entries.len().saturating_sub(1))
                            });
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn discover(&mut self, kind: Kind, cx: &mut Context<Self>) {
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        if self.loading.contains(&kind) {
            return;
        }
        if let Some(project) = self.remote_project.clone() {
            self.loading = Kind::ALL.to_vec();
            let work = cx
                .background_executor()
                .spawn(async move { outside.remote_catalog(&project) });
            cx.spawn(async move |this, cx| {
                let result = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.loading.clear();
                    match result {
                        Ok(catalog) => this.apply_remote_catalog(catalog),
                        Err(error) => {
                            this.errors = Kind::ALL
                                .into_iter()
                                .map(|kind| (kind, error.clone()))
                                .collect();
                        }
                    }
                    this.highlighted = this.current_index(cx);
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        self.loading.push(kind);
        self.errors.retain(|(k, _)| *k != kind);
        let work = cx.background_executor().spawn({
            let profile = self.profiles.get(&kind).cloned().unwrap_or_default();
            async move {
                let result = outside.models(kind, &profile);
                // Missing is a fact about the binary, not about the message it
                // produced. Resolve on the worker so the UI never probes paths.
                let missing = result.is_err() && outside.binary(kind).is_none();
                (result, missing)
            }
        });
        cx.spawn(async move |this, cx| {
            let (result, missing) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading.retain(|k| *k != kind);
                match result {
                    Ok(models) => {
                        this.catalogs.retain(|(k, _)| *k != kind);
                        this.catalogs.push((kind, models));
                    }
                    Err(error) => this.errors.push((kind, error)),
                }
                this.missing.retain(|k| *k != kind);
                if missing {
                    this.missing.push(kind);
                }
                if this.query(cx).is_empty() {
                    this.highlighted = this.current_index(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// A provider's tab. A remote project lists what its host reported; a
    /// local one, providers shown in Settings and known to be installed.
    fn listed(&self, kind: Kind) -> bool {
        if self.remote_project.is_some() {
            return kind == self.provider
                || self
                    .remote_providers
                    .as_ref()
                    .is_some_and(|providers| providers.contains(&kind));
        }
        kind == self.provider
            || (self.probed
                && !self.hidden.iter().any(|id| id == kind.id())
                && !self.missing.contains(&kind))
    }
    pub(crate) fn search_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
    fn query(&self, cx: &gpui::App) -> String {
        self.search.read(cx).text().to_lowercase()
    }
    fn entries(&self, cx: &gpui::App) -> Vec<ModelEntry> {
        let ModelTab::Harness(kind) = self.tab else {
            let query = self.query(cx);
            let mut entries: Vec<ModelEntry> = Vec::new();
            for choice in crate::settings::Preferences::favorites_in(cx) {
                let Some(kind) = Kind::parse(&choice.provider) else {
                    continue;
                };
                if kind != self.provider && self.hidden.iter().any(|id| id == kind.id()) {
                    continue;
                }
                let id = self.canonical_id(kind, choice.model.as_deref());
                if entries.iter().any(|e| {
                    e.kind == kind && self.same_choice(kind, e.id.as_deref(), id.as_deref())
                }) {
                    continue;
                }
                let name = self.saved_model_name(kind, id.as_deref());
                let name: SharedString = format!("{} · {}", kind.label(), name).into();
                if !query.is_empty() && !name.to_lowercase().contains(&query) {
                    continue;
                }
                entries.push(ModelEntry {
                    kind,
                    id,
                    name,
                    enabled: self.enabled(kind),
                    hidden: false,
                });
            }
            return self.without_hidden(entries, &query, cx);
        };
        let enabled = self.enabled(kind);
        let mut entries = vec![ModelEntry {
            kind,
            id: None,
            name: "Default".into(),
            enabled,
            hidden: false,
        }];
        for choice in crate::settings::Preferences::recents_in(cx) {
            if choice.provider == kind.id() && choice.model.is_some() {
                let id = self.canonical_id(kind, choice.model.as_deref());
                if !entries
                    .iter()
                    .any(|entry| self.same_choice(kind, entry.id.as_deref(), id.as_deref()))
                {
                    entries.push(ModelEntry {
                        kind,
                        name: self.saved_model_name(kind, id.as_deref()),
                        id,
                        enabled,
                        hidden: false,
                    });
                }
            }
        }
        if let Some((_, catalog)) = self.catalogs.iter().find(|(k, _)| *k == kind) {
            let additional: Vec<_> = catalog
                .iter()
                .filter(|model| {
                    model.id != "default"
                        && !entries.iter().any(|entry| {
                            self.same_choice(kind, entry.id.as_deref(), Some(model.id.as_str()))
                        })
                })
                .map(|model| ModelEntry {
                    kind,
                    id: Some(model.id.clone()),
                    name: model_display_name(kind, &model.id, &model.name),
                    enabled,
                    hidden: false,
                })
                .collect();
            entries.extend(additional);
        } else if kind == Kind::Claude && self.remote_project.is_none() {
            // Stable CLI aliases remain usable while discovery is loading.
            let additional: Vec<_> = ["sonnet", "opus", "haiku"]
                .into_iter()
                .filter(|id| {
                    !entries
                        .iter()
                        .any(|entry| self.same_choice(kind, entry.id.as_deref(), Some(*id)))
                })
                .map(|id| ModelEntry {
                    kind,
                    id: Some(id.into()),
                    name: model_name(kind, Some(id)),
                    enabled,
                    hidden: false,
                })
                .collect();
            entries.extend(additional);
        }
        // An override from the environment that the catalog doesn't name.
        if kind == self.provider
            && let Some(id) = &self.current
        {
            let id = self.canonical_id(kind, Some(id));
            if !entries
                .iter()
                .any(|e| self.same_choice(kind, e.id.as_deref(), id.as_deref()))
            {
                entries.push(ModelEntry {
                    kind,
                    name: self.saved_model_name(kind, id.as_deref()),
                    id,
                    enabled,
                    hidden: false,
                });
            }
        }
        let query = self.query(cx);
        let entries = entries
            .into_iter()
            .filter(|e| {
                query.is_empty()
                    || format!("{} {}", e.name, kind.label())
                        .to_lowercase()
                        .contains(&query)
            })
            .collect();
        self.without_hidden(entries, &query, cx)
    }
    /// Leave hidden models out, except the session's own and, while
    /// searching, the matches, which follow the visible ones.
    fn without_hidden(
        &self,
        entries: Vec<ModelEntry>,
        query: &str,
        cx: &gpui::App,
    ) -> Vec<ModelEntry> {
        let hidden = crate::settings::Preferences::hidden_models_for_cwd_in(&self.project, cx);
        if hidden.is_empty() {
            return entries;
        }
        let (mut visible, mut found) = (Vec::new(), Vec::new());
        for mut entry in entries {
            entry.hidden = entry.id.as_deref().is_some_and(|id| {
                hidden.iter().any(|choice| {
                    choice.provider == entry.kind.id()
                        && choice
                            .model
                            .as_deref()
                            .is_some_and(|h| self.same_choice(entry.kind, Some(h), Some(id)))
                })
            });
            let current = entry.kind == self.provider
                && self.same_choice(entry.kind, entry.id.as_deref(), self.current.as_deref());
            if !entry.hidden || current {
                visible.push(entry);
            } else if !query.is_empty() {
                found.push(entry);
            }
        }
        visible.extend(found);
        visible
    }
    fn enabled(&self, kind: Kind) -> bool {
        (kind == self.provider || self.switch_allowed)
            && !self.missing.contains(&kind)
            && (self.remote_project.is_none()
                || self
                    .remote_providers
                    .as_ref()
                    .is_some_and(|providers| providers.contains(&kind)))
    }
    fn saved_model_name(&self, kind: Kind, id: Option<&str>) -> SharedString {
        id.and_then(|id| self.catalog_model(kind, Some(id)))
            .map(|model| model_display_name(kind, &model.id, &model.name))
            .unwrap_or_else(|| cached_model_name(kind, id))
    }
    fn current_index(&self, cx: &gpui::App) -> usize {
        self.entries(cx)
            .iter()
            .position(|entry| {
                entry.kind == self.provider
                    && self.same_choice(entry.kind, entry.id.as_deref(), self.current.as_deref())
            })
            .unwrap_or(0)
    }
    fn persist_tab(&mut self, cx: &mut gpui::App) {
        if !self.tab_dirty {
            return;
        }
        self.tab_dirty = false;
        crate::settings::Preferences::set_picker_tab(Some(self.tab.pref_id().into()), cx);
    }
    fn select_tab(
        &mut self,
        tab: ModelTab,
        keep_query: bool,
        persist: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab == tab {
            if persist && self.tab_dirty {
                self.persist_tab(cx);
            }
            return;
        }
        self.tab = tab;
        self.tab_dirty = true;
        if persist {
            self.persist_tab(cx);
        }
        if let ModelTab::Harness(kind) = tab
            && !self.catalogs.iter().any(|(k, _)| *k == kind)
            && !self.errors.iter().any(|(k, _)| *k == kind)
            && !self.missing.contains(&kind)
        {
            self.discover(kind, cx);
        }
        if !keep_query {
            self.search.update(cx, |search, cx| {
                search.take(cx);
            });
        }
        self.highlighted = self.current_index(cx);
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }
    fn step(&mut self, direction: isize, cx: &mut Context<Self>) {
        let count = self.entries(cx).len();
        if count > 0 {
            self.highlighted =
                (self.highlighted as isize + direction).clamp(0, count as isize - 1) as usize;
            cx.notify();
        }
    }
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries(cx).into_iter().nth(ix)
            && entry.enabled
        {
            self.persist_tab(cx);
            remember_model(entry.kind, entry.id.clone(), cx);
            cx.emit(ModelPicked(entry.kind, entry.id));
        }
    }
    /// What both layouts say about one row.
    fn row_state(&self, ix: usize, entry: &ModelEntry, cx: &gpui::App) -> RowState {
        RowState {
            highlighted: self.highlighted == ix,
            current: entry.kind == self.provider
                && self.same_choice(entry.kind, entry.id.as_deref(), self.current.as_deref()),
            starred: self.favorite(entry.kind, entry.id.as_deref(), cx),
            favorite_target: (entry.kind, entry.id.clone()),
        }
    }
    /// Arrow keys and Enter act on the highlighted row from anywhere in the
    /// list, including its search field.
    fn navigable(&self, list: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        list.capture_action(cx.listener(|this, _: &input::Up, _, cx| {
            this.step(-1, cx);
            cx.stop_propagation();
        }))
        .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
            this.step(1, cx);
            cx.stop_propagation();
        }))
        .capture_action(cx.listener(|this, _: &input::Submit, _, cx| {
            this.pick(this.highlighted, cx);
            cx.stop_propagation();
        }))
    }
    fn tab(&self, tab: ModelTab, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.tab == tab;
        let id: SharedString = match tab {
            ModelTab::Favorites => "model-tab-favorites".into(),
            ModelTab::Harness(kind) => format!("model-tab-{}", kind.id()).into(),
        };
        div()
            .id(id.clone())
            .debug_selector({
                let selector = id.clone();
                move || selector.to_string()
            })
            .role(Role::Tab)
            .aria_label(tab.label())
            .aria_selected(selected)
            .group(id.clone())
            .cursor_pointer()
            .flex_shrink_0()
            .size(px(32.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .when(selected, |d| d.bg(content(0.12)))
            .when(!selected, |d| d.hover(|s| s.bg(content(0.08))))
            .child(tab.glyph(
                selected,
                16.,
                content(if selected { 1. } else { 0.45 }),
                Some(id),
            ))
            // Hovering an unselected provider selects it, as in the rail; the
            // pointer crossing the rail must not erase what was typed.
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if *hovered && !this.quick {
                    this.select_tab(tab, true, false, window, cx);
                }
            }))
            .on_click(
                cx.listener(move |this, _, window, cx| {
                    this.select_tab(tab, false, true, window, cx)
                }),
            )
            .into_any()
    }
}
impl Render for ModelList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.quick {
            return self.render_quick(cx);
        }
        let entries = self.entries(cx);
        let kind = match self.tab {
            ModelTab::Harness(kind) => Some(kind),
            _ => None,
        };
        let loading = kind.is_some_and(|kind| self.loading.contains(&kind));
        let error = kind.and_then(|kind| {
            self.errors
                .iter()
                .find(|(k, _)| *k == kind)
                .map(|(_, error)| error.clone())
        });
        let empty = match (self.tab, self.query(cx).is_empty()) {
            (ModelTab::Favorites, true) if entries.is_empty() => Some("No favorite models"),
            _ if entries.is_empty() => Some("No matching models"),
            _ => None,
        };
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .enumerate()
            .map(|(ix, entry)| {
                let state = self.row_state(ix, &entry, cx);
                let highlighted = state.highlighted && entry.enabled;
                let (current, starred) = (state.current, state.starred);
                let (star_kind, star_id) = state.favorite_target;
                let row_group: SharedString = format!("model-row-{ix}").into();
                div()
                    .id(("model-row", ix))
                    .group(row_group.clone())
                    .flex_shrink_0()
                    .h(px(32.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .text_size(px(13.))
                    .text_color(content(match (entry.enabled, entry.hidden) {
                        (false, _) => 0.3,
                        (true, true) => 0.5,
                        (true, false) => 1.,
                    }))
                    .when(highlighted, |d| d.bg(content(0.1)))
                    .when(!highlighted && entry.enabled, |d| {
                        d.hover(|s| s.bg(content(0.05)))
                    })
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.highlighted = ix;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .id(("model-option", ix))
                            .role(Role::ListBoxOption)
                            .aria_label(entry.name.clone())
                            .aria_selected(current)
                            .when(!entry.enabled, |d| {
                                d.aria_description(if self.missing.contains(&entry.kind) {
                                    if self.remote_project.is_some() { "This provider is not installed on the connected machine. Install it there, then retry model discovery" } else { "This provider is not installed. Install it, then retry model discovery" }
                                } else {
                                    "Wait for the current turn to finish before switching providers"
                                })
                            })
                            .cursor_pointer()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .px_1()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px(px(6.))
                                    .truncate()
                                    .child(entry.name.clone()),
                            )
                            .when(entry.hidden, |d| {
                                d.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .text_size(px(11.))
                                        .text_color(content(0.4))
                                        .child("Hidden"),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx))),
                    )
                    .child(
                        div()
                            .id(("model-star", ix))
                            .debug_selector(move || format!("model-star-{ix}"))
                            .role(Role::Button)
                            .aria_label(favorite_label(starred, &entry.name))
                            .cursor_pointer()
                            .size(px(24.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            // Revealed by hovering the row until it is a favorite.
                            .when(!starred, |d| {
                                d.opacity(0.)
                                    .group_hover(row_group.clone(), |s| s.opacity(1.))
                            })
                            .child(
                                icon(if starred { "star-filled" } else { "star" }, 14.)
                                    .text_color(content(if starred { 0.6 } else { 0.35 })),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_favorite(star_kind, star_id.clone(), cx)
                            })),
                    )
                    .when(current, |d| {
                        d.child(
                            div()
                                .size(px(24.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon("check-2", 14.).text_color(content(0.55))),
                        )
                    })
                    .into_any()
            })
            .collect();
        self.navigable(
            div()
                .id("model-flyout")
                .role(Role::Dialog)
                .aria_label("Models")
                .size_full()
                .min_h_0()
                .flex(),
            cx,
        )
        .child(
            div()
                .id("model-providers")
                .role(Role::TabList)
                .aria_label("Providers")
                .w(px(44.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .items_center()
                .gap_1()
                .p(px(6.))
                .border_r_1()
                .border_color(content(0.07))
                .child(self.tab(ModelTab::Favorites, cx))
                .children(
                    Kind::ALL
                        .into_iter()
                        .filter(|kind| self.listed(*kind))
                        .map(|kind| self.tab(ModelTab::Harness(kind), cx)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py(px(10.))
                        .border_b_1()
                        .border_color(content(0.07))
                        .text_color(content(1.))
                        .child(icon("search", 14.).text_color(content(0.5)))
                        .child(div().flex_1().min_w_0().child(self.search.clone())),
                )
                .child(
                    div()
                        .id("model-list")
                        .role(Role::ListBox)
                        .aria_label("Models")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_1()
                        .flex()
                        .flex_col()
                        .when_some(empty, |d, text| {
                            d.child(
                                div()
                                    .px_2()
                                    .py_3()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(text),
                            )
                        })
                        .children(rows)
                        .when(loading, |d| {
                            d.child(
                                div()
                                    .px_2()
                                    .py_2()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child("Loading models…"),
                            )
                        })
                        .when_some(error, |d, error| {
                            d.child(
                                div()
                                    .px_2()
                                    .py_2()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(error)
                                    .child(
                                        div()
                                            .id("retry-models")
                                            .role(Role::Button)
                                            .aria_label("Retry model discovery")
                                            .py_2()
                                            .child("Retry")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(kind) = kind {
                                                    this.discover(kind, cx);
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            )
                        }),
                ),
        )
        .into_any_element()
    }
}
impl ModelList {
    fn render_quick(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let entries = self.entries(cx);
        let kind = match self.tab {
            ModelTab::Harness(kind) => Some(kind),
            _ => None,
        };
        let loading = kind.is_some_and(|kind| self.loading.contains(&kind));
        let query = !self.query(cx).is_empty();
        let empty = entries.is_empty().then(|| {
            if query {
                "No matching models"
            } else if kind.is_none() {
                "No favorite models"
            } else if loading {
                "Loading models…"
            } else {
                "No models"
            }
        });
        let favorites = kind.is_none();
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .enumerate()
            .map(|(ix, entry)| {
                let state = self.row_state(ix, &entry, cx);
                let (highlighted, current, starred) =
                    (state.highlighted, state.current, state.starred);
                let (star_kind, star_id) = state.favorite_target;
                div()
                    .id(("quick-model", ix))
                    .group("quick-model-row")
                    .flex_shrink_0()
                    .h(px(32.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .when(highlighted, |d| d.bg(content(0.1)))
                    .when(!highlighted, |d| d.hover(|s| s.bg(content(0.06))))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.highlighted = ix;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .id(("quick-model-option", ix))
                            .role(Role::ListBoxOption)
                            .aria_label(entry.name.clone())
                            .aria_selected(current)
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(13.))
                            .text_color(content(1.))
                            .when(!entry.enabled, |d| d.opacity(0.35))
                            .when(entry.enabled && entry.hidden, |d| d.opacity(0.5))
                            .when(entry.enabled, |d| d.cursor_pointer())
                            .when(favorites, |d| d.child(provider_icon(entry.kind.id(), 14.)))
                            .child(div().min_w_0().truncate().child(entry.name.clone()))
                            .when(current, |d| {
                                d.child(icon("check-2", 14.).ml_auto().text_color(accent_color()))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx))),
                    )
                    .child(
                        div()
                            .id(("quick-model-star", ix))
                            .role(Role::Button)
                            .aria_label(favorite_label(starred, &entry.name))
                            .group("quick-model-star")
                            .cursor_pointer()
                            .size(px(32.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                icon(if starred { "star-filled" } else { "star" }, 14.)
                                    .text_color(content(0.35))
                                    .group_hover("quick-model-star", |s| s.text_color(content(1.))),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_favorite(star_kind, star_id.clone(), cx)
                            })),
                    )
                    .into_any_element()
            })
            .collect();
        let tabs: Vec<ModelTab> = std::iter::once(ModelTab::Favorites)
            .chain(
                Kind::ALL
                    .into_iter()
                    .filter(|kind| self.listed(*kind))
                    .map(ModelTab::Harness),
            )
            .collect();
        self.navigable(
            div()
                .id("quick-model-selector")
                .role(Role::Group)
                .aria_label("Model selector")
                .w_full()
                .flex()
                .flex_col(),
            cx,
        )
        .child(
            div()
                .id("quick-model-providers")
                .role(Role::TabList)
                .aria_label("Providers")
                .h(px(44.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .border_b_1()
                .border_color(content(0.08))
                .children(tabs.into_iter().map(|tab| {
                    let selected = self.tab == tab;
                    let id: SharedString = match tab {
                        ModelTab::Favorites => "quick-tab-favorites".into(),
                        ModelTab::Harness(kind) => format!("quick-tab-{}", kind.id()).into(),
                    };
                    div()
                        .id(id.clone())
                        .role(Role::Tab)
                        .aria_label(tab.label())
                        .aria_selected(selected)
                        .group(id.clone())
                        .cursor_pointer()
                        .flex_1()
                        .min_w_0()
                        .h(px(32.))
                        .rounded(px(8.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |d| d.bg(content(0.1)))
                        .when(!selected, |d| {
                            d.opacity(0.4).hover(|s| s.opacity(1.).bg(content(0.06)))
                        })
                        .child(tab.glyph(selected, 16., content(1.), None))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_tab(tab, false, true, window, cx)
                        }))
                })),
        )
        .child(
            div()
                .h(px(40.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_2()
                .px_4()
                .border_b_1()
                .border_color(content(0.08))
                .text_size(px(13.))
                .text_color(content(1.))
                .child(icon("search", 14.).text_color(content(0.4)))
                .child(div().flex_1().min_w_0().child(self.search.clone())),
        )
        .child(
            div()
                .id("quick-model-list")
                .role(Role::ListBox)
                .aria_label("Models")
                .h(px(240.))
                .flex_shrink_0()
                .overflow_y_scroll()
                .p_2()
                .flex()
                .flex_col()
                .when_some(empty, |d, text| {
                    d.child(
                        div()
                            .px_2()
                            .py_6()
                            .flex()
                            .justify_center()
                            .text_size(px(12.))
                            .text_color(content(0.45))
                            .child(text),
                    )
                })
                .children(rows),
        )
        .into_any_element()
    }
}

pub(crate) enum ProjectPicked {
    Project(String),
    Mono(String),
    New,
    Remote,
}

pub(crate) struct PickerMono {
    pub id: String,
    pub name: String,
    pub mascot: String,
    pub color: u32,
}

/// The project picker: a search field over the projects, the current one
/// first and checked, and "New project" at the foot.
pub(crate) struct ProjectPicker {
    appearance:
        std::collections::HashMap<String, monocode_core::project_appearance::ProjectAppearance>,
    projects: Vec<String>,
    monos: Vec<PickerMono>,
    active_mono: Option<String>,
    current: String,
    active: usize,
    allow_remote: bool,
    search: Entity<input::Input>,
    _changed: Subscription,
}
impl EventEmitter<ProjectPicked> for ProjectPicker {}
impl ProjectPicker {
    pub(crate) fn new(projects: &[String], current: &str, cx: &mut Context<Self>) -> Self {
        let search = search_field("Search projects", "Search projects...", 0.35, cx);
        let changed = cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
            this.active = 0;
            cx.notify();
        });
        let mut projects: Vec<String> = projects.to_vec();
        if let Some(ix) = projects.iter().position(|p| p == current) {
            let first = projects.remove(ix);
            projects.insert(0, first);
        }
        Self {
            appearance: Default::default(),
            projects,
            monos: Vec::new(),
            active_mono: None,
            current: current.into(),
            active: 0,
            allow_remote: false,
            search,
            _changed: changed,
        }
    }
    pub(crate) fn search_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
    pub(crate) fn allow_remote(mut self) -> Self {
        self.allow_remote = true;
        self
    }
    pub(crate) fn appearance(
        mut self,
        appearance: std::collections::HashMap<
            String,
            monocode_core::project_appearance::ProjectAppearance,
        >,
    ) -> Self {
        self.appearance = appearance;
        self
    }
    pub(crate) fn monos(
        mut self,
        monos: Vec<PickerMono>,
        active: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        self.active_mono = active.filter(|id| monos.iter().any(|mono| &mono.id == id));
        if !monos.is_empty() {
            self.search.update(cx, |search, cx| {
                search.set_placeholder("Search monos and projects...", cx)
            });
        }
        self.monos = monos;
        self
    }
    fn matching_monos(&self, cx: &gpui::App) -> Vec<&PickerMono> {
        let query = self.search.read(cx).text().trim().to_lowercase();
        self.monos
            .iter()
            .filter(|mono| mono.name.to_lowercase().contains(&query))
            .collect()
    }
    fn label(&self, path: &str) -> String {
        self.appearance
            .get(path)
            .map_or_else(|| basename(path), |a| a.label(path))
    }
    fn matches(&self, cx: &gpui::App) -> Vec<String> {
        let query = self.search.read(cx).text().trim().to_lowercase();
        self.projects
            .iter()
            .filter(|path| {
                query.is_empty()
                    || format!("{}\n{}", self.label(path), path)
                        .to_lowercase()
                        .contains(&query)
            })
            .cloned()
            .collect()
    }
    fn step(&mut self, direction: isize, cx: &mut Context<Self>) {
        let count = self.matching_monos(cx).len() + self.matches(cx).len();
        if count > 0 {
            self.active = (self.active as isize + direction).clamp(0, count as isize - 1) as usize;
            cx.notify();
        }
    }
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        let monos = self.matching_monos(cx);
        if let Some(mono) = monos.get(ix) {
            cx.emit(ProjectPicked::Mono(mono.id.clone()));
        } else if let Some(path) = self
            .matches(cx)
            .into_iter()
            .nth(ix.saturating_sub(monos.len()))
        {
            cx.emit(ProjectPicked::Project(path));
        }
    }
}
/// `prettyParent`: the folder holding a project, with the home folder as `~`.
pub(crate) fn pretty_parent(path: &str) -> String {
    let parent = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    monocode_core::util::paths::tilde(&parent)
}
impl Render for ProjectPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let matches = self.matches(cx);
        let focused = self.search.focus_handle(cx).is_focused(window);
        let matching_monos = self.matching_monos(cx);
        let mono_count = matching_monos.len();
        let mut rows: Vec<AnyElement> = matching_monos
            .into_iter()
            .enumerate()
            .map(|(ix, mono)| {
                let active = self.active == ix;
                let current = self.active_mono.as_ref() == Some(&mono.id);
                div()
                    .id(("project-picker-mono", ix))
                    .debug_selector({
                        let id = mono.id.clone();
                        move || format!("project-picker-mono-{id}")
                    })
                    .role(Role::ListBoxOption)
                    .aria_label(format!("{}, Mono", mono.name))
                    .aria_selected(current)
                    .cursor_pointer()
                    .flex_shrink_0()
                    .h(px(36.))
                    .px(px(10.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .text_color(content(if active { 1. } else { 0.75 }))
                    .when(active, |d| d.bg(content(0.1)))
                    .when(!active, |d| {
                        d.hover(|s| s.bg(content(0.05)).text_color(content(1.)))
                    })
                    .child(
                        div()
                            .size(px(16.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if current {
                                icon("check-2", 14.)
                                    .text_color(content(1.))
                                    .into_any_element()
                            } else {
                                crate::monos::avatar::avatar(
                                    &mono.mascot,
                                    mono.color,
                                    "idle",
                                    16.,
                                    true,
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(mono.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .child("Mono"),
                    )
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.active = ix;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx)))
                    .into_any_element()
            })
            .collect();
        rows.extend(matches.into_iter().enumerate().map(|(project_ix, path)| {
            let ix = mono_count + project_ix;
            let active = self.active == ix;
            let current = self.active_mono.is_none() && path == self.current;
            div()
                .id(("project-option", ix))
                .debug_selector(move || format!("project-picker-project-{project_ix}"))
                .role(Role::ListBoxOption)
                .aria_label(self.label(&path))
                .aria_description(path.clone())
                .aria_selected(current)
                .cursor_pointer()
                .flex_shrink_0()
                .h(px(36.))
                .px(px(10.))
                .gap(px(10.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .text_color(content(if active { 1. } else { 0.75 }))
                .when(active, |d| d.bg(content(0.1)))
                .when(!active, |d| {
                    d.hover(|s| s.bg(content(0.05)).text_color(content(1.)))
                })
                .child(
                    div()
                        .size(px(16.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if current {
                            icon("check-2", 14.)
                                .text_color(content(1.))
                                .into_any_element()
                        } else {
                            if is_remote_path(&path) {
                                icon("globe", 14.)
                                    .text_color(content(0.6))
                                    .into_any_element()
                            } else {
                                crate::project_settings::project_icon(
                                    &self.appearance.get(&path).cloned().unwrap_or_default(),
                                    &path,
                                    14.,
                                )
                            }
                        }),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_shrink_0()
                        .max_w(px(286. - 12. - 20. - 36.))
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(self.label(&path)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .max_w(px(112.))
                        .truncate()
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .text_color(content(0.4))
                        .child(pretty_parent(&path)),
                )
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.active = ix;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx)))
                .into_any()
        }));
        let empty = rows.is_empty();
        div()
            .id("project-picker")
            .debug_selector(|| "project-picker".into())
            .role(Role::Dialog)
            .aria_label("Project picker")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Submit, _, cx| {
                this.pick(this.active, cx);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .h(px(44.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px_3()
                    .border_b_1()
                    .border_color(content(0.07))
                    .text_color(content(1.))
                    .child(icon("search", 16.).text_color(content(if focused {
                        0.7
                    } else {
                        0.45
                    })))
                    .child(div().flex_1().min_w_0().child(self.search.clone())),
            )
            .child(
                div()
                    .id("project-list")
                    .role(Role::ListBox)
                    .aria_label(if self.monos.is_empty() {
                        "Projects"
                    } else {
                        "Monos and projects"
                    })
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .when(empty, |d| {
                        d.child(
                            div()
                                .px(px(10.))
                                .py(px(20.))
                                .flex()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(content(0.45))
                                .child(if self.monos.is_empty() {
                                    "No projects found"
                                } else {
                                    "No monos or projects found"
                                }),
                        )
                    })
                    .children(rows),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(content(0.07))
                    .p(px(6.))
                    .child(
                        div()
                            .id("project-new")
                            .role(Role::Button)
                            .aria_label("New project")
                            .group("project-new")
                            .cursor_pointer()
                            .h(px(36.))
                            .px(px(10.))
                            .gap(px(10.))
                            .rounded(px(8.))
                            .flex()
                            .items_center()
                            .text_size(px(13.))
                            .text_color(content(0.75))
                            .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                            .child(
                                icon("plus", 16.)
                                    .text_color(content(0.75))
                                    .group_hover("project-new", |s| s.text_color(content(1.))),
                            )
                            .child("New project")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ProjectPicked::New))),
                    )
                    .when(self.allow_remote, |d| {
                        d.child(
                            div()
                                .id("project-remote")
                                .role(Role::Button)
                                .aria_label("Open folder on a machine")
                                .cursor_pointer()
                                .h(px(36.))
                                .px(px(10.))
                                .gap(px(10.))
                                .rounded(px(8.))
                                .flex()
                                .items_center()
                                .text_size(px(13.))
                                .text_color(content(0.75))
                                .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                                .child(icon("globe", 16.).text_color(content(0.75)))
                                .child("Open folder on a machine…")
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(ProjectPicked::Remote)),
                                ),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod project_picker_tests {
    use super::*;

    #[gpui::test]
    fn a_trailing_space_in_the_query_still_matches_projects(cx: &mut gpui::TestAppContext) {
        let picker = cx.update(|cx| {
            cx.new(|cx| {
                ProjectPicker::new(
                    &["/work/monocode".into(), "/work/other".into()],
                    "/work/other",
                    cx,
                )
            })
        });
        picker.update(cx, |picker, cx| {
            picker
                .search
                .update(cx, |search, cx| search.set_text("mono ".into(), cx));
        });
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.matches(cx), ["/work/monocode".to_owned()]);
        });
    }
}

#[cfg(test)]
mod outside_tests {
    use super::*;
    use crate::outside::fake::Fake;
    use std::sync::Arc;

    #[gpui::test]
    fn the_list_hides_providers_the_machine_lacks_and_loads_its_models(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::outside::install(
                Arc::new(Fake {
                    models: vec![Model {
                        id: "deep".into(),
                        name: "Deep".into(),
                        alias_target: None,
                        efforts: vec![],
                        default_effort: None,
                        fast: false,
                        thinking: false,
                        default: true,
                        tiers: vec![],
                        controls: vec![],
                    }],
                    missing: vec![Kind::Claude],
                    ..Default::default()
                }),
                cx,
            )
        });
        let list = cx.update(|cx| {
            cx.new(|cx| ModelList::new_for(Kind::Codex, None, "/work/app", Default::default(), cx))
        });
        cx.run_until_parked();
        list.read_with(cx, |list, _| {
            assert_eq!(list.missing, [Kind::Claude]);
            assert_eq!(list.catalogs.len(), 1);
            assert_eq!(list.catalogs[0].0, Kind::Codex);
            assert!(list.loading.is_empty());
        });
    }

    #[gpui::test]
    fn without_the_outside_services_nothing_is_discovered(cx: &mut gpui::TestAppContext) {
        let list = cx.update(|cx| {
            cx.new(|cx| ModelList::new_for(Kind::Codex, None, "/work/app", Default::default(), cx))
        });
        cx.run_until_parked();
        list.read_with(cx, |list, _| {
            assert!(list.missing.is_empty() && list.catalogs.is_empty());
        });
    }
}
