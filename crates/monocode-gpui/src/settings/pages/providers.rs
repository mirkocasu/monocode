use crate::accounts::{Key, UsageWatch};
use crate::ui::{AnchorSlot, icon, provider_icon, secondary_button};
use crate::{
    input::Input,
    settings::{
        ModelChoice, Preferences, SettingsView, model_is_hidden,
        widgets::{OptionIcon, note},
    },
    theme::*,
};
use gpui::{
    AnyElement, Context, Entity, Focusable, SharedString, Subscription, Task, div, prelude::*, px,
};
use monocode_core::{catalog, provider::Kind};
use std::{cell::RefCell, collections::HashMap};

pub(in crate::settings) struct ProvidersState {
    pub(in crate::settings) poll: Option<Task<()>>,
    pub(in crate::settings) accounts: Option<Subscription>,
    /// Keeps the usage of every listed account fresh, and its countdowns
    /// ticking, while the page shows.
    pub(in crate::settings) usage: HashMap<Key, UsageWatch>,
    pub(in crate::settings) binary_anchors: RefCell<HashMap<Kind, AnchorSlot>>,
    pub(in crate::settings) scope: String,
    pub(in crate::settings) models: HashMap<Kind, crate::settings::provider_models::Catalog>,
    pub(in crate::settings) models_generation: u64,
    /// The Agent CLI whose models are listed for hiding.
    pub(in crate::settings) models_open: Option<Kind>,
    pub(in crate::settings) model_filter: Entity<Input>,
    pub(in crate::settings) model_query: String,
}

impl ProvidersState {
    pub(in crate::settings) fn new(model_filter: Entity<Input>) -> Self {
        Self {
            poll: None,
            accounts: None,
            usage: HashMap::new(),
            binary_anchors: RefCell::default(),
            scope: "global".into(),
            models: HashMap::new(),
            models_generation: 0,
            models_open: None,
            model_filter,
            model_query: String::new(),
        }
    }
}
/// Identities that could not be read are asked for again this often; the
/// usage watches keep the usage itself fresh.
const USAGE_RECHECK: std::time::Duration = std::time::Duration::from_secs(300);

impl SettingsView {
    /// Loads each provider's accounts and usage as the page opens, and keeps
    /// them current while it shows.
    pub(in crate::settings) fn watch_providers(&mut self, cx: &mut Context<Self>) {
        self.providers.accounts = crate::accounts::ui(cx).map(|center| {
            cx.observe(&center, |this, _, cx| {
                this.watch_usage(cx);
                cx.notify();
            })
        });
        self.watch_usage(cx);
        self.load_accounts(cx);
        self.providers.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(USAGE_RECHECK).await;
                if this.update(cx, |this, cx| this.load_accounts(cx)).is_err() {
                    break;
                }
            }
        }));
    }
    /// Watches the usage of the accounts the page lists, so the shared usage
    /// clock keeps it and tells the page when a countdown moves.
    fn watch_usage(&mut self, cx: &mut Context<Self>) {
        let Some(data) = crate::accounts::get(cx) else {
            return;
        };
        let keys: Vec<Key> = {
            let data = data.read(cx);
            monocode_core::accounts::providers()
                .flat_map(|kind| {
                    data.accounts(kind)
                        .iter()
                        .map(move |account| Key::new(kind, data.profile(&account.id), None))
                })
                .collect()
        };
        let usage = &mut self.providers.usage;
        if keys.len() == usage.len() && keys.iter().all(|key| usage.contains_key(key)) {
            return;
        }
        let mut kept = HashMap::new();
        data.update(cx, |data, cx| {
            for key in keys {
                let watch = usage
                    .remove(&key)
                    .unwrap_or_else(|| data.watch_key(key.clone(), cx));
                kept.insert(key, watch);
            }
        });
        *usage = kept;
    }
    fn load_accounts(&mut self, cx: &mut Context<Self>) {
        if let Some(center) = crate::accounts::get(cx) {
            center.update(cx, |center, cx| {
                for kind in monocode_core::accounts::providers() {
                    center.load_provider(kind, false, cx);
                }
            });
        }
    }
    pub(super) fn providers_page(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = &self.prefs;
        let accounts = if let Some(center) = crate::accounts::ui(cx) {
            center.update(cx, |center, cx| {
                center.settings_rows(p.mask_emails, p.show_remaining_usage, cx)
            })
        } else {
            vec![note("Provider accounts load with the workspace.")]
        };
        let usage = vec![
            self.row(
                Some("show-remaining-usage"),
                true,
                "Show remaining usage",
                Some("Show remaining capacity in usage meters.".into()),
                self.toggle(
                    "show-remaining-usage",
                    "Show remaining usage",
                    p.show_remaining_usage,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.show_remaining_usage = on),
                ),
            ),
            self.row(
                Some("mask-emails"),
                false,
                "Mask account emails",
                Some("Hide email addresses until clicked.".into()),
                self.toggle(
                    "mask-emails",
                    "Mask account emails",
                    p.mask_emails,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.mask_emails = on),
                ),
            ),
        ];
        let mut options = vec![(
            "global".into(),
            SharedString::from("Global"),
            Some(Box::new(|| icon("globe", 14.).into_any_element()) as OptionIcon),
        )];
        options.extend(self.ctx.projects.iter().map(|(path, label)| {
            (
                path.clone(),
                SharedString::from(label.clone()),
                Some(Box::new(|| icon("folder", 14.).into_any_element()) as OptionIcon),
            )
        }));
        let scope = self.providers.scope.clone();
        let action = self.select(
            "provider-scope",
            "Provider defaults scope",
            &scope,
            options,
            None,
            cx,
            |this, value, cx| {
                this.providers.scope = value;
                cx.notify();
            },
        );
        let mode = p.new_chat_mode().to_owned();
        let binaries = self.discovery.data.binaries.clone();
        let mut clis = vec![
            self.row(
                Some("new-chat-model"),
                true,
                "New chats start with",
                Some(
                    match mode.as_str() {
                        "default" => "Each provider's own default model.",
                        "pinned" => "The model chosen for each provider below.",
                        _ => "The model you last picked for each provider.",
                    }
                    .into(),
                ),
                vec![self.segmented(
                    "new-chat-model",
                    "New chats start with",
                    &mode,
                    &[
                        ("last", "Last used"),
                        ("default", "Provider default"),
                        ("pinned", "Chosen model"),
                    ],
                    cx,
                    |this, mode, cx| this.update(cx, |p| p.new_chat_model = Some(mode.into())),
                )],
            ),
        ];
        for kind in Kind::ALL {
            self.load_provider_models(kind, false, cx);
            let p = &self.prefs;
            let installed = binaries
                .iter()
                .find(|(k, _)| *k == kind)
                .and_then(|(_, p)| p.as_ref());
            let project = if scope == "global" {
                None
            } else {
                p.project_providers.get(&scope)
            };
            let selected = project
                .and_then(|p| p.provider.as_deref())
                .or(p.default_provider.as_deref())
                == Some(kind.id());
            let globally_hidden = p.hidden_providers.iter().any(|id| id == kind.id());
            let locked = scope != "global" && globally_hidden;
            let visible = !globally_hidden
                && !project.is_some_and(|p| p.hidden.iter().any(|id| id == kind.id()));
            let catalog = self.providers.models.get(&kind);
            let loading_models = catalog.is_some_and(|catalog| catalog.loading);
            let model_error = catalog.and_then(|catalog| catalog.error.clone());
            let models = self.provider_models_for(kind);
            let selected_model = project
                .and_then(|p| p.models.get(kind.id()))
                .or(p.default_models.get(kind.id()))
                .cloned()
                .or_else(|| models.first().map(|m| m.0.clone()));
            let label = div()
                .flex()
                .items_center()
                .gap_2()
                .child(provider_icon(kind.id(), 16.))
                .child(kind.label())
                .child({
                    let slot = self
                        .providers
                        .binary_anchors
                        .borrow_mut()
                        .entry(kind)
                        .or_default()
                        .clone();
                    secondary_button(
                        SharedString::from(format!("binary-{}", kind.id())),
                        format!("Show {} CLI details", kind.label()),
                        false,
                        false,
                    )
                    .relative()
                    .size_6()
                    .p_0()
                    .justify_center()
                    .child(slot.probe())
                    .child(icon("folder-open", 14.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_management(
                            super::super::management::Target::Cli(kind),
                            window,
                            cx,
                        )
                    }))
                })
                .child(
                    div()
                        .rounded_full()
                        .bg(content(0.1))
                        .px(px(6.))
                        .py(px(2.))
                        .text_size(px(10.))
                        .text_color(content(0.6))
                        .child(if installed.is_some() {
                            "INSTALLED"
                        } else {
                            "NOT INSTALLED"
                        }),
                );
            let mut controls = vec![
                secondary_button(
                    SharedString::from(format!("default-provider-{}", kind.id())),
                    if selected {
                        "Default"
                    } else {
                        "Use by default"
                    },
                    false,
                    selected || selected_model.is_none() || installed.is_none(),
                )
                .child(if selected {
                    "Default"
                } else {
                    "Use by default"
                })
                .when(
                    !selected && selected_model.is_some() && installed.is_some(),
                    |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            let scope = this.providers.scope.clone();
                            this.update(cx, |p| {
                                if scope == "global" {
                                    p.default_provider = Some(kind.id().into());
                                } else {
                                    p.project_providers.entry(scope).or_default().provider =
                                        Some(kind.id().into());
                                }
                            })
                        }))
                    },
                )
                .into_any_element(),
            ];
            if installed.is_some() || selected_model.is_some() {
                let placeholder = if loading_models {
                    "Loading models…"
                } else if model_error.is_some() {
                    "Models unavailable"
                } else {
                    "No models available"
                };
                controls.insert(
                    0,
                    self.select(
                        kind.id(),
                        kind.label(),
                        selected_model.as_deref().unwrap_or(placeholder),
                        models
                            .iter()
                            .map(|(id, name)| (id.clone(), SharedString::from(name.clone()), None))
                            .collect(),
                        None,
                        cx,
                        move |this, model, cx| {
                            let scope = this.providers.scope.clone();
                            this.update(cx, |p| {
                                if scope == "global" {
                                    p.default_models.insert(kind.id().into(), model);
                                } else {
                                    p.project_providers
                                        .entry(scope)
                                        .or_default()
                                        .models
                                        .insert(kind.id().into(), model);
                                }
                            });
                        },
                    ),
                );
            }
            if installed.is_some()
                && !loading_models
                && (models.is_empty() || model_error.is_some())
            {
                controls.insert(
                    1,
                    secondary_button(
                        SharedString::from(format!("retry-models-{}", kind.id())),
                        format!("Retry loading {} models", kind.label()),
                        false,
                        false,
                    )
                    .debug_selector(move || format!("settings-retry-models-{}", kind.id()))
                    .child("Retry")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_provider_models(kind, true, cx);
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            let hidden_in_scope = if scope == "global" {
                p.hidden_models.clone()
            } else {
                p.hidden_models_for(&scope)
            };
            let hidden_models = models
                .iter()
                .filter(|(id, _)| id != "default" && model_is_hidden(&hidden_in_scope, kind, id))
                .count();
            let open = self.providers.models_open == Some(kind);
            if installed.is_some() && !models.is_empty() {
                controls.push(
                    secondary_button(
                        SharedString::from(format!("models-{}", kind.id())),
                        format!("Choose which {} models the picker shows", kind.label()),
                        false,
                        false,
                    )
                    .aria_expanded(open)
                    .gap_1()
                    .child("Models")
                    .child(icon(if open { "chevron-up" } else { "chevron-down" }, 12.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let open = this.providers.models_open != Some(kind);
                        this.providers.models_open = open.then_some(kind);
                        this.providers.model_query.clear();
                        this.providers.model_filter.update(cx, |input, cx| {
                            input.set_text(String::new(), cx);
                            if open {
                                window.focus(&input.focus_handle(cx), cx);
                            }
                        });
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            if installed.is_some() {
                controls.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(content(0.5))
                                .child(if locked {
                                    "Hidden globally"
                                } else {
                                    "Show in picker"
                                }),
                        )
                        .child(self.toggle(
                            kind.id(),
                            "Show provider in the model picker",
                            visible,
                            locked,
                            cx,
                            move |this, on, cx| {
                                let scope = this.providers.scope.clone();
                                this.update(cx, |p| {
                                    let hidden = if scope == "global" {
                                        &mut p.hidden_providers
                                    } else {
                                        &mut p.project_providers.entry(scope).or_default().hidden
                                    };
                                    hidden.retain(|id| id != kind.id());
                                    if !on {
                                        hidden.push(kind.id().into());
                                    }
                                })
                            },
                        ))
                        .into_any_element(),
                );
            }
            let description = installed
                .map(|_| {
                    if let Some(error) = &model_error {
                        return format!("Could not load models: {error}");
                    }
                    if loading_models {
                        return "Loading models…".into();
                    }
                    if models.is_empty() {
                        return "No models available.".into();
                    }
                    let mut text = format!(
                        "{} {} available",
                        models.len(),
                        if models.len() == 1 { "model" } else { "models" }
                    );
                    if hidden_models > 0 {
                        text.push_str(&format!(", {hidden_models} hidden"));
                    }
                    text + "."
                })
                .unwrap_or_else(|| kind.unavailable_hint());
            clis.push(self.row(None, false, label, Some(description.into()), controls));
            if open && installed.is_some() && !models.is_empty() {
                clis.push(self.model_visibility(kind, &scope, &models, cx));
            }
        }
        if self.discovery_loading() {
            clis.insert(1, note("Checking installed CLIs…"));
        }
        // Any installed harness that can write one-off text, with the models
        // its sessions have listed; the harness default when none are loaded.
        let mut background = vec![(
            "auto".to_owned(),
            SharedString::from("Automatic"),
            None::<OptionIcon>,
        )];
        for kind in Kind::ALL {
            let installed = binaries.iter().any(|(k, p)| *k == kind && p.is_some());
            if !installed || !monocode_core::session_title::supports(kind) {
                continue;
            }
            let models = self.provider_models_for(kind);
            if !models.is_empty() {
                background.extend(models.iter().map(|(id, name)| {
                    (
                        format!("{}:{id}", kind.id()),
                        SharedString::from(format!("{} · {name}", kind.label())),
                        Some(provider_option_icon(kind.id().into())),
                    )
                }));
            } else {
                background.push((
                    format!("{}:", kind.id()),
                    SharedString::from(format!("{} · Default model", kind.label())),
                    Some(provider_option_icon(kind.id().into())),
                ));
            }
        }
        let p = &self.prefs;
        let background_value = p
            .background_model
            .as_ref()
            .map(|c| format!("{}:{}", c.provider, c.model.as_deref().unwrap_or_default()))
            .unwrap_or_else(|| "auto".into());
        if !background.iter().any(|(v, _, _)| *v == background_value) {
            // A saved pick whose catalog is not loaded keeps its own label.
            let choice = p.background_model.clone().unwrap_or(ModelChoice {
                provider: String::new(),
                model: None,
            });
            background.push((
                background_value.clone(),
                SharedString::from(format!(
                    "{} · {}",
                    Kind::from_id(&choice.provider).label(),
                    choice.model.as_deref().unwrap_or("Default model")
                )),
                Some(provider_option_icon(choice.provider.clone().into())),
            ));
        }
        let background = vec![self.row(
            Some("background-model"),
            true,
            "Background model",
            Some("Writes session titles, worktree branch names, commit messages and pull requests. Automatic uses each session's provider and its quick model.".into()),
            vec![self.select(
                "background-model",
                "Background model",
                &background_value,
                background,
                Some(240.),
                cx,
                |this, value, cx| {
                    this.update(cx, |p| {
                        p.background_model = value.split_once(':').map(|(provider, model)| {
                            ModelChoice {
                                provider: provider.into(),
                                model: (!model.is_empty()).then(|| model.into()),
                            }
                        });
                    })
                },
            )],
        )];
        let advanced=vec![
            self.row(Some("idle-agents"),true,"Keep idle agents ready",Some("Keep up to this many idle agents running for faster follow-ups. Uses additional memory.".into()),vec![self.segmented("idle-agents","Keep idle agents ready",&p.idle_agents.to_string(),&[("0","None"),("1","1"),("2","2"),("3","3"),("5","5")],cx,|this,value,cx|if let Ok(value)=value.parse(){this.update(cx,|p|p.idle_agents=value)})]),
            self.row(Some("claude-hooks"),false,"Claude Code hooks",Some("Run your configured Claude Code hooks. Changes apply on the next turn.".into()),self.toggle("claude-hooks","Claude Code hooks",p.claude_hooks,false,cx,|this,on,cx|this.update(cx,|p|p.claude_hooks=on))),
            self.row(Some("claude-entrypoint"),false,"Identify as Monocode to Claude (experimental)",Some("Report Monocode as the client instead of the default sdk-cli, which community tests show uses the 5-hour limit up to ~2x faster. Anthropic hasn't confirmed this or whether relabeling is allowed. Applies to new sessions.".into()),self.toggle("claude-entrypoint","Identify as Monocode to Claude",p.claude_entrypoint,false,cx,|this,on,cx|this.update(cx,|p|p.claude_entrypoint=on)))];
        vec![
            self.group(
                Some("provider-accounts"),
                true,
                "Accounts",
                Some("Manage sign-ins and choose accounts for each project.".into()),
                Some(self.refresh_button("refresh-provider-accounts", "Refresh", cx)),
                accounts,
            ),
            self.group(None, false, "Usage and privacy", None, None, usage),
            self.group(
                Some("agent-clis"),
                false,
                "Agent CLIs",
                Some("Choose available agents and default models for new conversations.".into()),
                Some(action),
                clis,
            ),
            self.group(
                None,
                false,
                "Background tasks",
                Some("Small jobs Monocode runs with a model on your behalf.".into()),
                None,
                background,
            ),
            self.group(None, false, "Advanced", None, None, advanced),
        ]
    }
}

fn provider_option_icon(provider: SharedString) -> OptionIcon {
    Box::new(move || provider_icon(&provider, 14.).into_any_element())
}

impl SettingsView {
    /// The open CLI's models, each with a switch for the model picker.
    /// At project scope a model hidden globally stays off and locked.
    fn model_visibility(
        &mut self,
        kind: Kind,
        scope: &str,
        models: &[(String, String)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = &self.prefs;
        let globally = |id: &str| model_is_hidden(&p.hidden_models, kind, id);
        let hidden_here = |id: &str| {
            if scope == "global" {
                globally(id)
            } else {
                p.project_hidden_models
                    .get(scope)
                    .is_some_and(|choices| model_is_hidden(choices, kind, id))
            }
        };
        let query = self.providers.model_query.trim().to_lowercase();
        let shown: Vec<(String, SharedString)> = models
            .iter()
            .filter(|(id, _)| id != "default")
            .map(|(id, name)| {
                (
                    id.clone(),
                    crate::pickers::model_display_name(kind, id, name),
                )
            })
            .filter(|(id, name)| {
                query.is_empty()
                    || name.to_lowercase().contains(&query)
                    || id.to_lowercase().contains(&query)
            })
            .collect();
        let editable: Vec<String> = shown
            .iter()
            .filter(|(id, _)| scope == "global" || !globally(id))
            .map(|(id, _)| id.clone())
            .collect();
        let any_hidden = editable.iter().any(|id| hidden_here(id));
        let any_shown = editable.iter().any(|id| !hidden_here(id));
        let bulk = |label: &'static str, hide: bool, enabled: bool, cx: &mut Context<Self>| {
            let ids = editable.clone();
            secondary_button(
                SharedString::from(format!("models-{}-{label}", kind.id())),
                label,
                false,
                !enabled,
            )
            .child(label)
            .when(enabled, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    let ids = ids.clone();
                    let scope = this.providers.scope.clone();
                    this.update(cx, |p| {
                        for id in &ids {
                            set_hidden(p, &scope, kind, id, hide);
                        }
                    })
                }))
            })
            .into_any_element()
        };
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .child(
                div()
                    .h(px(28.))
                    .max_w(px(240.))
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(content(0.1))
                    .px_2()
                    .child(icon("search-01", 14.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(self.providers.model_filter.clone()),
                    ),
            )
            .child(div().flex_1())
            .child(bulk("Show all", false, any_hidden, cx))
            .child(bulk("Hide all", true, any_shown, cx));
        let rows: Vec<AnyElement> = shown
            .iter()
            .map(|(id, name)| {
                let locked = scope != "global" && globally(id);
                let visible = !locked && !hidden_here(id);
                let model = id.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .text_color(content(if visible { 1. } else { 0.5 }))
                                    .child(name.clone()),
                            )
                            .when(name.as_ref() != id, |d| {
                                d.child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(content(0.35))
                                        .child(id.clone()),
                                )
                            }),
                    )
                    .when(locked, |d| {
                        d.child(
                            div()
                                .text_size(px(12.))
                                .text_color(content(0.5))
                                .child("Hidden globally"),
                        )
                    })
                    .child(self.toggle(
                        format!("model-{}-{id}", kind.id()),
                        format!("Show {name} in the model picker"),
                        visible,
                        locked,
                        cx,
                        move |this, on, cx| {
                            let scope = this.providers.scope.clone();
                            this.update(cx, |p| set_hidden(p, &scope, kind, &model, !on))
                        },
                    ))
                    .into_any_element()
            })
            .collect();
        div()
            .debug_selector(move || format!("settings-models-{}", kind.id()))
            .mx_4()
            .mb_3()
            .rounded_md()
            .border_1()
            .border_color(content(0.07))
            .bg(content(0.02))
            .child(header)
            .when(rows.is_empty(), |d| d.child(note("No matching models.")))
            .child(
                div()
                    .id(SharedString::from(format!("models-list-{}", kind.id())))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .pb_1()
                    .children(rows),
            )
            .into_any_element()
    }
}

/// Hide or show a model at one scope: "global" or a project path.
fn set_hidden(p: &mut Preferences, scope: &str, kind: Kind, model: &str, hide: bool) {
    let choice = ModelChoice {
        provider: kind.id().into(),
        model: Some(model.into()),
    };
    let hidden = if scope == "global" {
        &mut p.hidden_models
    } else {
        p.project_hidden_models.entry(scope.into()).or_default()
    };
    hidden.retain(|old| {
        !(old.provider == kind.id()
            && old
                .model
                .as_deref()
                .is_some_and(|old_id| catalog::same_cached_model(kind, old_id, model)))
    });
    if hide {
        hidden.push(choice);
    }
}
