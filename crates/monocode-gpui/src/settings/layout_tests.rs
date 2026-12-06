use super::*;
use crate::workspace::LayoutMode;
use gpui::{
    Bounds, MouseButton, TestAppContext, VisualTestContext, WindowBounds, WindowHandle,
    WindowOptions, point, size,
};

fn window(section: Section, cx: &mut TestAppContext) -> WindowHandle<SettingsView> {
    let window = cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(1200.), px(800.)),
                ))),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    SettingsView::new(
                        section,
                        Preferences::default(),
                        SettingsContext::default(),
                        cx,
                    )
                })
            },
        )
        .unwrap()
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    window
}

#[gpui::test]
fn workspace_style_is_only_offered_under_the_new_layout(cx: &mut TestAppContext) {
    let window = window(Section::Appearance, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    for classic in [false, true, false] {
        window
            .update(visual, |view, _, cx| {
                view.ctx.layout = if classic {
                    LayoutMode::Classic
                } else {
                    LayoutMode::Boxy
                };
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("settings-new-layout-style-boxy")
                .is_some(),
            !classic
        );
        assert_eq!(
            visual
                .debug_bounds("settings-new-layout-style-rounded")
                .is_some(),
            !classic
        );
    }
}

#[gpui::test]
fn skills_document_has_its_own_full_height_pane_and_compact_actions(cx: &mut TestAppContext) {
    let window = window(Section::Skills, cx);
    window
        .update(cx, |view, _, cx| {
            let path = std::path::PathBuf::from("/project/.agents/skills/review/SKILL.md");
            view.discovery
                .data
                .store(data::Found::Skills(vec![data::Skill {
                    name: "review".into(),
                    description: "Review changes".into(),
                    path: path.clone(),
                    scope: "project".into(),
                    provider: "agents".into(),
                    origin: None,
                }]));
            view.skills.preview = Some(path);
            view.skills.preview_text = Some(Ok(skill_document::DocumentData::new(format!(
                "---\nname: review\n---\n# Review\n\n{}",
                "Instructions.\n\n".repeat(150)
            ))));
            cx.notify();
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let left = visual.debug_bounds("skills-list-scroll").unwrap();
    let right = visual.debug_bounds("skill-preview-pane").unwrap();
    let body = visual.debug_bounds("skill-document").unwrap();
    assert_eq!(left.size.height, px(800.));
    assert_eq!(right.size.height, px(800.));
    assert!(right.left() >= left.right());
    assert!(body.bottom() <= right.bottom());
    assert!(body.size.height > px(600.));
    assert!(visual.debug_bounds("transcript").is_none());
    for id in [
        "skill-preview-action",
        "skill-copy-action",
        "skill-reveal-action",
    ] {
        assert_eq!(
            visual.debug_bounds(id).unwrap().size,
            size(px(20.), px(20.))
        );
    }
    let changed_events = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let count = changed_events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&window.entity(cx).unwrap(), move |_, event, _| {
            if matches!(event, SettingsEvent::Changed(_)) {
                count.set(count.get() + 1);
            }
        })
    });
    let source = visual
        .debug_bounds("settings-skill-document-source")
        .unwrap();
    assert!(source.size.width < px(100.));
    visual.simulate_click(source.center(), Default::default());
    visual.run_until_parked();
    window
        .update(visual, |view, _, _| {
            assert_eq!(view.skills.source_paths.len(), 1)
        })
        .unwrap();
    assert_eq!(
        changed_events.get(),
        0,
        "skill preview/source is view state, not a global preference change"
    );
    visual.simulate_resize(size(px(700.), px(800.)));
    visual.run_until_parked();
    // Deliver the frame that applies the measured Skills container breakpoint.
    visual.update(|window, cx| {
        window.simulate_next_frame(cx);
    });
    visual.run_until_parked();
    let left = visual.debug_bounds("skills-list-scroll").unwrap();
    let right = visual.debug_bounds("skill-preview-pane").unwrap();
    assert!(
        right.top() >= left.bottom(),
        "list={left:?}, preview={right:?}"
    );
    assert_eq!(left.size.width, px(700.));
    assert_eq!(right.size.width, px(700.));
    assert!(visual.debug_bounds("skill-document").unwrap().size.height > px(200.));
}

#[gpui::test]
fn mono_mascot_is_beside_name_and_sidebar_switch_stays_visible(cx: &mut TestAppContext) {
    let window = window(Section::Monos, cx);
    window
        .update(cx, |view, _, cx| {
            view.ctx.monos = vec![MonoSetting {
                id: "layout-mono".into(),
                name: "Big Boss".into(),
                mascot: "ghost".into(),
                color: 0xee99bb,
                projects: vec!["monocode".into(), "mono-web".into()],
                show: false,
                folders: false,
            }];
            cx.notify();
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let mascot = visual.debug_bounds("settings-mono-mascot").unwrap();
    let switch = visual
        .debug_bounds("settings-toggle-mono-sidebar-show")
        .unwrap();
    let reset = visual.debug_bounds("settings-mono-reset").unwrap();
    assert_eq!(mascot.size, size(px(16.), px(16.)));
    assert_eq!(switch.size, size(px(36.), px(20.)));
    let name = visual.debug_bounds("settings-mono-name").unwrap();
    assert!(mascot.right() < name.left());
    assert!(mascot.left() < px(200.));
    assert!(switch.left() > px(800.));
    assert!(switch.right() <= reset.left());
    assert!(reset.right() <= px(1200.));
    assert!((mascot.top() - switch.top()).abs() < px(4.));
    assert!(
        visual
            .debug_bounds("settings-toggle-mono-sidebar-folders")
            .is_none()
    );
    visual.simulate_click(reset.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("settings-management-dialog").is_some());
    window
        .update(visual, |view, window, cx| {
            view.close_management(window, cx);
            cx.notify();
        })
        .unwrap();
    visual.simulate_resize(size(px(700.), px(800.)));
    visual.run_until_parked();
    let switch = visual
        .debug_bounds("settings-toggle-mono-sidebar-show")
        .unwrap();
    assert_eq!(switch.size, size(px(36.), px(20.)));
    assert!(switch.right() <= px(700.));
}

#[gpui::test]
fn a_slider_drag_previews_each_step_and_keeps_the_value_once(cx: &mut TestAppContext) {
    let window = window(Section::Appearance, cx);
    let view = window.root(cx).unwrap();
    let events = std::rc::Rc::new(RefCell::new(Vec::new()));
    let seen = events.clone();
    cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &SettingsEvent, _| match event {
            SettingsEvent::Changed(p) => seen.borrow_mut().push(("changed", p.theme_hue)),
            SettingsEvent::Preview(p) => seen.borrow_mut().push(("preview", p.theme_hue)),
            _ => {}
        })
        .detach()
    });
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    let track = visual.debug_bounds("settings-slider-hue").unwrap();
    let y = track.center().y;
    let mods = gpui::Modifiers::none();
    visual.simulate_mouse_down(point(track.left(), y), MouseButton::Left, mods);
    for step in 1..=4 {
        let x = track.left() + px(6. + 30. * step as f32);
        visual.simulate_mouse_move(point(x, y), MouseButton::Left, mods);
    }
    let away = point(track.right() + px(200.), y - px(200.));
    visual.simulate_mouse_move(away, MouseButton::Left, mods);
    visual.simulate_mouse_up(away, MouseButton::Left, mods);
    visual.run_until_parked();
    let events = events.borrow();
    let previews = events.iter().filter(|(kind, _)| *kind == "preview").count();
    let changes: Vec<_> = events
        .iter()
        .filter(|(kind, _)| *kind == "changed")
        .collect();
    assert!(previews >= 5, "{events:?}");
    assert_eq!(changes, [&("changed", 360)], "{events:?}");
    window
        .update(visual, |view, _, _| {
            assert_eq!(view.prefs.theme_hue, 360);
            assert!(view.sliders.drag.is_none());
        })
        .unwrap();
}

#[gpui::test]
fn search_lands_only_on_rows_the_pages_draw(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    for section in Section::all() {
        window
            .update(visual, |view, _, cx| {
                view.ctx.mobile = Some(Default::default());
                view.select_section(section, cx);
            })
            .unwrap();
        visual.run_until_parked();
    }
    window
        .update(visual, |view, _, cx| {
            let compositor = cx.compositor_name();
            let drawn: std::collections::BTreeSet<&str> =
                view.search.targets.borrow().keys().copied().collect();
            let indexed: std::collections::BTreeSet<&str> = model::INDEX
                .iter()
                .map(|entry| entry.0)
                .chain(
                    model::COMPOSITOR_INDEX
                        .iter()
                        .filter(|(only, _)| *only == compositor)
                        .map(|(_, entry)| entry.0),
                )
                .collect();
            // Rows search does not offer yet.
            let unindexed = ["mono-menu-bar-icon", "new-layout-style", "search-panel"];
            let missing: Vec<_> = indexed.difference(&drawn).collect();
            let hidden: Vec<_> = drawn
                .difference(&indexed)
                .filter(|id| !unindexed.contains(id))
                .collect();
            assert!(missing.is_empty(), "indexed but never drawn: {missing:?}");
            assert!(hidden.is_empty(), "drawn but not indexed: {hidden:?}");
        })
        .unwrap();
}

#[gpui::test]
fn a_switch_stays_beside_its_label_on_a_narrow_page(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(size(px(520.), px(800.)));
    visual.run_until_parked();
    // Deliver the frame that applies the measured width.
    visual.update(|window, cx| window.simulate_next_frame(cx));
    visual.run_until_parked();
    let mut offset = |row: &'static str, control: &'static str| {
        let row = visual.debug_bounds(row).unwrap();
        visual.debug_bounds(control).unwrap().top() - row.top()
    };
    let tabs = offset("settings-row-file-tabs", "settings-file-tabs-pane");
    assert!(
        tabs > px(30.),
        "wide controls move below the label: {tabs:?}"
    );
    for (row, switch) in [
        (
            "settings-row-file-word-wrap",
            "settings-toggle-file-word-wrap",
        ),
        ("settings-row-search-panel", "settings-toggle-search-panel"),
        ("settings-row-sounds", "settings-toggle-sounds"),
        (
            "settings-row-notifications",
            "settings-toggle-notifications",
        ),
    ] {
        let top = offset(row, switch);
        assert!(top < px(16.), "{row}: {top:?}");
    }
}

#[gpui::test]
fn search_results_are_found_once_per_query(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    window
        .update(cx, |view, _, cx| {
            let compositor = cx.compositor_name();
            view.search.query = "theme".into();
            let found = view.search_results(compositor);
            assert!(found.len() > 1);
            // Frames list what the cache holds rather than searching again.
            view.search.results.borrow_mut().1.truncate(1);
            assert_eq!(view.search_results(compositor), found[..1]);
            view.search.query = "hue".into();
            assert!(
                view.search_results(compositor)
                    .iter()
                    .any(|result| result.setting == Some("hue"))
            );
        })
        .unwrap();
}

#[gpui::test]
fn a_management_job_finishes_after_a_page_switch(cx: &mut TestAppContext) {
    let window = window(Section::Monos, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    let mono = MonoSetting {
        id: "switch-mono".into(),
        name: "Big Boss".into(),
        mascot: "ghost".into(),
        color: 0xee99bb,
        projects: Vec::new(),
        show: true,
        folders: false,
    };
    window
        .update(visual, |view, window, cx| {
            view.ctx.monos = vec![mono.clone()];
            view.open_management(management::Target::ResetMono(mono), window, cx);
            view.submit_management(cx);
            assert!(view.management.editor.as_ref().unwrap().busy);
            view.select_section(Section::General, cx);
        })
        .unwrap();
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("settings-management-dialog").is_none(),
        "the form stays with its page"
    );
    window
        .update(visual, |view, _, cx| {
            view.management_finished(Err("The mono is busy.".into()), cx);
            view.select_section(Section::Monos, cx);
        })
        .unwrap();
    visual.run_until_parked();
    assert!(visual.debug_bounds("settings-management-dialog").is_some());
    window
        .update(visual, |view, _, cx| {
            let editor = view.management.editor.as_ref().unwrap();
            assert_eq!(editor.error.as_deref(), Some("The mono is busy."));
            assert!(!editor.busy);
            view.select_section(Section::General, cx);
            assert!(
                view.management.editor.is_none(),
                "an idle form closes with its page"
            );
        })
        .unwrap();
}

#[gpui::test]
fn pages_find_what_they_list_once(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    window
        .update(cx, |view, _, cx| {
            view.discovery.reads_machine = true;
            view.refresh(cx);
            assert!(
                view.discovery.task.is_none(),
                "General lists nothing found on disk"
            );
            view.select_section(Section::Skills, cx);
            assert_eq!(view.discovery.discovering, Some(data::Part::Skills));
            // Finish it by hand, so nothing reads the real skill folders.
            view.discovery.task = None;
            view.discovery.discovering = None;
            view.discovery.discovered.insert(data::Part::Skills);
            view.select_section(Section::General, cx);
            view.select_section(Section::Skills, cx);
            assert!(view.discovery.task.is_none(), "found once, shown again");
            view.refresh(cx);
            assert_eq!(
                view.discovery.discovering,
                Some(data::Part::Skills),
                "a refresh finds it again"
            );
            view.discovery.task = None;
        })
        .unwrap();
}

#[gpui::test]
fn a_found_page_does_not_wait_on_another_pages_discovery(cx: &mut TestAppContext) {
    let window = window(Section::Skills, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    window
        .update(visual, |view, _, cx| {
            view.discovery.reads_machine = true;
            view.discovery
                .data
                .store(data::Found::Skills(vec![data::Skill {
                    name: "review".into(),
                    description: String::new(),
                    path: "/project/.agents/skills/review/SKILL.md".into(),
                    scope: "project".into(),
                    provider: "agents".into(),
                    origin: None,
                }]));
            view.discovery.discovered.insert(data::Part::Skills);
            view.select_section(Section::Providers, cx);
            assert_eq!(view.discovery.discovering, Some(data::Part::Binaries));
            // Leave the CLIs unresolved, as a slow lookup would.
            view.discovery.task = None;
            view.select_section(Section::Skills, cx);
        })
        .unwrap();
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("skill-preview-action").is_some(),
        "the skills found stay listed while Providers looks for its CLIs"
    );
}

#[gpui::test]
fn claude_is_asked_about_mcp_health_once_until_the_answer_is_stale(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    window
        .update(cx, |view, _, cx| {
            view.discovery.reads_machine = true;
            view.mcp.health_cache = Some(pages::McpHealth {
                cwd: view.discovery.selected_project.clone(),
                account: view.mcp.accounts.0.clone(),
                at: std::time::Instant::now(),
                result: Ok(vec![monocode_core::mcp::ServerHealth {
                    name: "docs".into(),
                    status: "Connected",
                    http: false,
                }]),
            });
            view.select_section(Section::Mcp, cx);
            // Nothing here reads the real MCP configs or runs the CLI.
            view.discovery.task = None;
            assert!(view.mcp.health.is_none(), "a fresh answer is reused");
            assert!(
                view.discovery
                    .data
                    .mcp
                    .iter()
                    .any(|server| server.name == "docs"
                        && server.status == super::data::McpStatus::Live("Connected"))
            );
            view.select_section(Section::General, cx);
            let cache = view.mcp.health_cache.as_mut().unwrap();
            cache.at = cache.at.checked_sub(pages::HEALTH_TTL).unwrap();
            view.select_section(Section::Mcp, cx);
            view.discovery.task = None;
            assert!(view.mcp.health.is_some(), "a stale answer is asked again");
            view.mcp.health = None;
        })
        .unwrap();
}

#[gpui::test]
fn the_selected_option_keeps_its_icon_in_the_open_list(cx: &mut TestAppContext) {
    let window = window(Section::Appearance, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    let trigger = visual
        .debug_bounds("settings-select-workspace-theme")
        .unwrap();
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    window
        .update(visual, |view, _, _| {
            assert_eq!(view.prefs.workspace_theme, PALETTES[0].0)
        })
        .unwrap();
    for option in [
        "settings-option-icon-workspace-theme-0",
        "settings-option-icon-workspace-theme-1",
    ] {
        assert!(visual.debug_bounds(option).is_some(), "{option}");
    }
}

#[gpui::test]
fn the_mute_menu_follows_its_trigger(cx: &mut TestAppContext) {
    let window = window(Section::Inbox, cx);
    window
        .update(cx, |view, _, cx| {
            view.ctx.cwd = "/work/monocode".into();
            view.prefs.notification_projects = serde_json::json!([{
                "id": "local:/work/monocode",
                "name": "monocode",
                "detail": "/work/monocode",
                "kind": "local",
                "paths": ["/work/monocode"],
            }]);
            cx.notify();
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let trigger = visual.debug_bounds("settings-mute-project-0").unwrap();
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    visual.simulate_resize(size(px(700.), px(800.)));
    visual.run_until_parked();
    let moved = visual.debug_bounds("settings-mute-project-0").unwrap();
    assert_ne!(moved, trigger);
    window
        .update(visual, |view, _, _| {
            let anchor = view.mute_menu_anchor().unwrap();
            assert_eq!(anchor.center(), moved.center());
        })
        .unwrap();
}

#[gpui::test]
fn a_missing_worktree_cannot_be_revealed(cx: &mut TestAppContext) {
    let window = window(Section::Worktrees, cx);
    window
        .update(cx, |view, _, cx| {
            view.discovery.selected_project = "/work/monocode".into();
            view.discovery.data.worktrees = data::ResultTrees {
                main: "/work/monocode".into(),
                trees: vec![data::Tree {
                    tree: monocode_core::git::Worktree {
                        path: "/work/gone".into(),
                        branch: Some("gone".into()),
                        head: "abc".into(),
                        main: false,
                        missing: true,
                        locked: false,
                    },
                    dirty: None,
                    unpushed: 0,
                }],
                ..Default::default()
            };
            cx.notify();
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let reveal = visual.debug_bounds("settings-reveal-tree-0").unwrap();
    // The test platform cannot reveal a path, so a click that tried would
    // fail here.
    visual.simulate_click(reveal.center(), Default::default());
    visual.run_until_parked();
}

#[gpui::test]
fn the_skills_filter_runs_once_per_query_and_list(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    let skill = |name: &str| data::Skill {
        name: name.into(),
        description: String::new(),
        path: format!("/project/.agents/skills/{name}/SKILL.md").into(),
        scope: "project".into(),
        provider: "agents".into(),
        origin: None,
    };
    window
        .update(cx, |view, _, _| {
            view.discovery
                .data
                .store(data::Found::Skills(vec![skill("review"), skill("deploy")]));
            view.skills.query = "Review".into();
            assert_eq!(view.skill_matches(), [0]);
            // Frames reuse what the cache holds rather than filtering again.
            view.skills.matches.borrow_mut().as_mut().unwrap().2 = vec![1];
            assert_eq!(view.skill_matches(), [1]);
            view.skills.query = "deploy".into();
            assert_eq!(view.skill_matches(), [1]);
            view.discovery
                .data
                .store(data::Found::Skills(vec![skill("deploy"), skill("review")]));
            assert_eq!(view.skill_matches(), [0]);
        })
        .unwrap();
}

#[gpui::test]
fn the_chat_background_is_looked_up_once_per_path(cx: &mut TestAppContext) {
    let window = window(Section::General, cx);
    let dir = std::env::temp_dir().join(format!(
        "monocode-settings-background-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("background.png");
    std::fs::write(&image, b"").unwrap();
    let image = image.display().to_string();
    let gone = dir.join("gone.png").display().to_string();
    window
        .update(cx, |view, _, cx| {
            view.prefs.chat_background = Some(image.clone());
            assert_eq!(view.chat_background_image(), Some(image.clone()));
            std::fs::remove_file(&image).unwrap();
            assert_eq!(
                view.chat_background_image(),
                Some(image.clone()),
                "frames reuse the first look"
            );
            view.select_section(Section::Appearance, cx);
            assert_eq!(view.chat_background_image(), None, "the page looks again");
            view.prefs.chat_background = Some(gone.clone());
            *view.appearance.chat_background_file.borrow_mut() = Some((gone.clone(), true));
            assert_eq!(view.chat_background_image(), Some(gone.clone()));
            view.refresh(cx);
            assert_eq!(view.chat_background_image(), None, "Refresh looks again");
        })
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn the_providers_page_loads_usage_once_per_visit_not_per_frame(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        crate::accounts::install(crate::store::Database::new(store), cx)
    });
    let loads = |cx: &mut TestAppContext| {
        cx.update(|cx| crate::accounts::get(cx).unwrap().read(cx).provider_loads)
    };
    let window = window(Section::General, cx);
    assert_eq!(loads(cx), 0, "another page has no use for it");
    window
        .update(cx, |view, _, cx| {
            view.select_section(Section::Providers, cx)
        })
        .unwrap();
    let on_entry = loads(cx);
    assert!(on_entry > 0);
    for _ in 0..4 {
        cx.refresh().unwrap();
        cx.run_until_parked();
    }
    assert_eq!(loads(cx), on_entry, "drawing the page loads nothing");
}

#[gpui::test]
fn the_account_rows_follow_the_preferences_without_a_frame(cx: &mut TestAppContext) {
    cx.skip_drawing();
    cx.update(|cx| {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        crate::accounts::install(crate::store::Database::new(store), cx);
    });
    let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
    let ui_notifies = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ui_count = ui_notifies.clone();
    cx.update(|cx| {
        cx.observe(&ui, move |_, _| {
            ui_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
    });
    let mut prefs = Preferences::default();
    prefs.mask_emails = !prefs.mask_emails;
    prefs.show_remaining_usage = !prefs.show_remaining_usage;
    cx.update(|cx| cx.set_global(prefs.clone()));
    assert_eq!(
        cx.update(|cx| crate::accounts::display_preferences(cx)),
        (prefs.mask_emails, prefs.show_remaining_usage)
    );
    assert_eq!(
        ui_notifies.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "changing mask/remaining preferences notifies Accounts UI once"
    );
    // Changing an unrelated preference does not notify Accounts UI.
    prefs.theme = "light".into();
    cx.update(|cx| cx.set_global(prefs));
    assert_eq!(ui_notifies.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[gpui::test]
fn settings_observes_accounts_only_while_providers_section_is_open(cx: &mut TestAppContext) {
    cx.skip_drawing();
    cx.update(|cx| {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        crate::accounts::install(crate::store::Database::new(store), cx);
    });
    let window = window(Section::General, cx);
    let settings = window.entity(cx).unwrap();
    let notifies = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = notifies.clone();
    cx.update(|cx| {
        cx.observe(&settings, move |_, _| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
    });
    let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
    ui.update(cx, |_, cx| cx.notify());
    assert_eq!(
        notifies.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Accounts notify must not re-render Settings outside Providers"
    );
    window
        .update(cx, |view, _, cx| {
            view.select_section(Section::Providers, cx)
        })
        .unwrap();
    let after_switch = notifies.load(std::sync::atomic::Ordering::SeqCst);
    ui.update(cx, |_, cx| cx.notify());
    assert_eq!(
        notifies.load(std::sync::atomic::Ordering::SeqCst),
        after_switch + 1,
        "Accounts notify updates Settings while Providers is open"
    );
    window
        .update(cx, |view, _, cx| view.select_section(Section::General, cx))
        .unwrap();
    let after_leave = notifies.load(std::sync::atomic::Ordering::SeqCst);
    ui.update(cx, |_, cx| cx.notify());
    assert_eq!(
        notifies.load(std::sync::atomic::Ordering::SeqCst),
        after_leave,
        "leaving Providers stops observing Accounts"
    );
}

#[gpui::test]
fn a_busy_form_locks_its_inputs_without_a_frame(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let window = window(Section::Skills, cx);
    let locked = |cx: &mut TestAppContext| {
        window
            .update(cx, |view, _, cx| {
                let editor = view.management.editor.as_ref().unwrap();
                (
                    editor.name.read(cx).is_read_only(),
                    editor.body.read(cx).is_read_only(),
                )
            })
            .unwrap()
    };
    window
        .update(cx, |view, window, cx| {
            view.open_management(super::management::Target::Skill, window, cx)
        })
        .unwrap();
    assert_eq!(locked(cx), (false, false));
    window
        .update(cx, |view, _, cx| {
            view.management.editor.as_mut().unwrap().set_busy(true, cx)
        })
        .unwrap();
    assert_eq!(locked(cx), (true, true));
    window
        .update(cx, |view, _, cx| {
            view.management.editor.as_mut().unwrap().set_busy(false, cx)
        })
        .unwrap();
    assert_eq!(locked(cx), (false, false));
}

#[gpui::test]
fn the_about_row_follows_the_updater_by_itself(cx: &mut TestAppContext) {
    let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
    let updater = cx
        .update(|cx| crate::notifications::updater::shared(crate::store::Database::new(store), cx));
    let window = window(Section::General, cx);
    let view = window.root(cx).unwrap();
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = notified.clone();
    let _observe = cx.update(|cx| cx.observe(&view, move |_, _| count.set(count.get() + 1)));
    updater.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(notified.get(), 1);
}

#[test]
fn a_context_changes_with_its_remote_service_not_with_a_copy_of_it() {
    let directory = std::env::temp_dir().join(format!(
        "native-settings-remote-{}",
        monocode_core::util::ids::new_id()
    ));
    let service = std::sync::Arc::new(monocode_core::remote::Connections::new(&directory));
    let context = SettingsContext {
        remote: Some(SharedRemote(service.clone())),
        ..Default::default()
    };
    assert_eq!(context.clone(), context);
    let replaced = SettingsContext {
        remote: Some(SharedRemote(std::sync::Arc::new(
            monocode_core::remote::Connections::new(&directory),
        ))),
        ..Default::default()
    };
    assert_ne!(replaced, context);
    let _ = std::fs::remove_dir_all(directory);
}

fn install_accounts(cx: &mut TestAppContext) -> Entity<crate::accounts::AccountData> {
    let store = crate::store::Database::new(
        monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
    );
    cx.update(|cx| crate::accounts::install(store, cx));
    cx.update(|cx| crate::accounts::get(cx).unwrap())
}

#[gpui::test]
fn switching_the_projects_account_finds_its_mcp_servers_again(cx: &mut TestAppContext) {
    use monocode_core::provider::Kind;
    let accounts = install_accounts(cx);
    let window = window(Section::General, cx);
    window
        .update(cx, |view, _, cx| {
            view.discovery.reads_machine = true;
            view.discovery.selected_project = "/work/app".into();
            view.refresh(cx);
            view.select_section(Section::Mcp, cx);
            // Found by hand, so nothing reads the real configs or runs the CLI.
            view.discovery.task = None;
            view.discovery.discovering = None;
            view.discovery.discovered.insert(data::Part::Mcp);
            view.mcp.health = None;
            view.mcp.health_cache = Some(pages::McpHealth {
                cwd: "/work/app".into(),
                account: view.mcp.accounts.0.clone(),
                at: std::time::Instant::now(),
                result: Ok(Vec::new()),
            });
        })
        .unwrap();
    let mut book = accounts.read_with(cx, |accounts, _| accounts.book().clone());
    let work = book.add(Kind::Claude, "Work").unwrap();
    book.select(Kind::Claude, "/work/app", &work.id).unwrap();
    accounts.update(cx, |accounts, cx| {
        accounts.replace_book_for_test(book, cx);
        cx.notify();
    });
    window
        .update(cx, |view, _, _| {
            assert_eq!(
                view.discovery.discovering,
                Some(data::Part::Mcp),
                "the new account's servers are found"
            );
            assert!(
                view.mcp.health.is_some(),
                "Claude is asked about the new account's servers"
            );
            view.discovery.task = None;
            view.discovery.discovering = None;
            view.mcp.health = None;
        })
        .unwrap();
}

#[gpui::test]
fn the_providers_page_keeps_its_usage_countdowns_ticking(cx: &mut TestAppContext) {
    use monocode_core::{provider::Kind, usage};
    let accounts = install_accounts(cx);
    let resets_at = std::sync::Arc::new(std::sync::Mutex::new(0i64));
    let fetched = resets_at.clone();
    accounts.update(cx, |accounts, _| {
        accounts.set_usage_fetcher(std::sync::Arc::new(move |_, _, _| {
            let now = monocode_core::time::now_ms() as i64;
            // Just over two hours: the countdown reads "2h" for one more second.
            let at = now + 2 * 3_600_000 + 1_000;
            *fetched.lock().unwrap() = at;
            Ok(usage::Snapshot {
                windows: vec![usage::Window {
                    used_percent: 100.,
                    minutes: 300,
                    resets_at: Some(at),
                }],
                updated_at: now,
                ..Default::default()
            })
        }));
    });
    let window = window(Section::Providers, cx);
    let view = window.update(cx, |_, _, cx| cx.entity()).unwrap();
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = notified.clone();
    cx.update(|cx| {
        cx.observe(&view, move |_, _| count.set(count.get() + 1))
            .detach()
    });
    let at = *resets_at.lock().unwrap();
    assert!(at > 0, "the page loads its accounts' usage");
    while monocode_core::time::duration(at - monocode_core::time::now_ms() as i64) == "2h" {
        std::thread::sleep(Duration::from_millis(20));
    }
    cx.executor().advance_clock(Duration::from_secs(31));
    cx.run_until_parked();
    assert!(
        notified.get() > 0,
        "the usage clock tells the page its countdown moved"
    );
    cx.executor().advance_clock(Duration::from_secs(31 * 60));
    cx.run_until_parked();
    accounts.read_with(cx, |accounts, _| {
        assert!(
            accounts
                .usage_state(Kind::Claude, monocode_core::accounts::DEFAULT, None)
                .is_some(),
            "a watched account's usage is kept"
        )
    });
    window
        .update(cx, |view, _, cx| {
            view.select_section(Section::General, cx);
            assert!(view.providers.usage.is_empty(), "leaving drops the watches");
        })
        .unwrap();
}

#[gpui::test]
fn provider_models_load_without_open_chats_via_outside(cx: &mut TestAppContext) {
    use monocode_core::{catalog::Model, provider::Kind};
    let model = Model {
        alias_target: None,
        id: "gpt-5-codex".into(),
        name: "GPT-5 Codex".into(),
        efforts: Vec::new(),
        default_effort: None,
        fast: false,
        thinking: false,
        default: true,
        tiers: Vec::new(),
        controls: Vec::new(),
    };
    cx.update(|cx| {
        crate::outside::install(
            std::sync::Arc::new(crate::outside::fake::Fake {
                models: vec![model],
                missing: Kind::ALL
                    .into_iter()
                    .filter(|kind| *kind != Kind::Codex)
                    .collect(),
                ..Default::default()
            }),
            cx,
        );
    });
    let window = window(Section::Providers, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    window
        .update(visual, |view, _, cx| {
            assert!(
                view.ctx.catalogs.is_empty(),
                "no open chats provide catalogs"
            );
            view.discovery.reads_machine = true;
            view.refresh(cx);
        })
        .unwrap();
    visual.run_until_parked();
    window
        .update(visual, |view, _, _| {
            assert_eq!(
                view.provider_models_for(Kind::Codex),
                vec![("gpt-5-codex".into(), "GPT-5 Codex".into())]
            );
            assert!(!view.providers.models[&Kind::Codex].loading);
            assert!(view.providers.models[&Kind::Codex].error.is_none());
        })
        .unwrap();
    let trigger = visual
        .debug_bounds("settings-select-codex")
        .expect("installed provider shows model selector without open chats");
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    let option = visual
        .debug_bounds("settings-option-codex-0")
        .expect("loaded model choice opens from the dropdown");
    visual.simulate_click(option.center(), Default::default());
    visual.run_until_parked();
    window
        .update(visual, |view, _, _| {
            assert_eq!(
                view.prefs.default_models.get("codex").map(String::as_str),
                Some("gpt-5-codex")
            );
        })
        .unwrap();
}

#[gpui::test]
fn provider_model_errors_and_empty_results_offer_retry_and_ignore_stale_results(
    cx: &mut TestAppContext,
) {
    use monocode_core::provider::Kind;
    let window = window(Section::Providers, cx);
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    let old_generation = window
        .update(visual, |view, _, cx| {
            view.discovery
                .data
                .binaries
                .push((Kind::Codex, Some("/fixture/codex".into())));
            view.load_provider_models(Kind::Codex, false, cx);
            let generation = view.providers.models[&Kind::Codex].generation;
            view.provider_models_finished(
                Kind::Codex,
                generation,
                Err("Sign in required".into()),
                cx,
            );
            generation
        })
        .unwrap();
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("settings-retry-models-codex").is_some(),
        "a failed model load offers Retry"
    );
    // An empty disabled trigger must not open a blank popover on click.
    let trigger = visual.debug_bounds("settings-select-codex").unwrap();
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    window
        .update(visual, |view, _, _| {
            assert!(view.select.open.is_none());
        })
        .unwrap();

    // Clicking Retry bumps generation; a stale completion from the previous run is ignored.
    let retry = visual.debug_bounds("settings-retry-models-codex").unwrap();
    visual.simulate_click(retry.center(), Default::default());
    visual.run_until_parked();
    window
        .update(visual, |view, _, cx| {
            let current = view.providers.models[&Kind::Codex].generation;
            assert!(current > old_generation);
            view.provider_models_finished(
                Kind::Codex,
                old_generation,
                Ok(vec![("stale".into(), "Stale".into())]),
                cx,
            );
            assert!(
                view.providers.models[&Kind::Codex].loading,
                "stale result must be ignored"
            );
            assert!(view.providers.models[&Kind::Codex].models.is_empty());
            view.provider_models_finished(
                Kind::Codex,
                current,
                Ok(vec![("fresh".into(), "Fresh".into())]),
                cx,
            );
            assert!(!view.providers.models[&Kind::Codex].loading);
            assert_eq!(
                view.providers.models[&Kind::Codex].models,
                vec![("fresh".into(), "Fresh".into())]
            );
        })
        .unwrap();
    visual.run_until_parked();
    assert!(visual.debug_bounds("settings-retry-models-codex").is_none());
}

#[cfg(unix)]
#[gpui::test]
fn saving_cli_path_configures_cli_invalidates_cache_and_reloads_models_from_new_cli(
    cx: &mut TestAppContext,
) {
    use crate::outside::Outside;
    use monocode_core::{accounts::Profile, catalog, provider::Kind};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, atomic::AtomicBool};

    struct ResetCli(Kind);
    impl Drop for ResetCli {
        fn drop(&mut self) {
            monocode_core::cli::configure(&HashMap::new());
            catalog::invalidate_all(self.0);
        }
    }

    struct FxCliOutside {
        inner: crate::outside::fake::Fake,
    }
    impl Outside for FxCliOutside {
        fn models(&self, kind: Kind, account: &Profile) -> Result<Vec<catalog::Model>, String> {
            if kind == Kind::Fx {
                catalog::models_for_blocking(kind, account)
            } else {
                self.inner.models(kind, account)
            }
        }
        fn remote_models(
            &self,
            project: &str,
            kind: Kind,
        ) -> Result<Vec<catalog::Model>, String> {
            self.inner.remote_models(project, kind)
        }
        fn remote_catalog(&self, project: &str) -> Result<catalog::RemoteCatalog, String> {
            self.inner.remote_catalog(project)
        }
        fn binary(&self, kind: Kind) -> Option<PathBuf> {
            if kind == Kind::Fx {
                monocode_core::provider::resolve(kind)
            } else {
                None
            }
        }
        fn skills(
            &self,
            cwd: &str,
            disabled: Option<Vec<String>>,
        ) -> Vec<monocode_core::skills::DiscoveredSkill> {
            self.inner.skills(cwd, disabled)
        }
        fn mcp_discover(
            &self,
            cwd: &str,
            accounts: &monocode_core::mcp::Accounts,
        ) -> Result<Vec<monocode_core::mcp::McpConnection>, String> {
            self.inner.mcp_discover(cwd, accounts)
        }
        fn commands(
            &self,
            kind: Kind,
            cwd: &Path,
            cancel: Arc<AtomicBool>,
        ) -> Result<Vec<monocode_core::provider::NativeCommand>, String> {
            self.inner.commands(kind, cwd, cancel)
        }
        fn title(
            &self,
            text: monocode_core::session_title::TextModel,
            cwd: &Path,
            message: &str,
            cancel: Arc<AtomicBool>,
        ) -> Option<monocode_core::session_title::GeneratedTitle> {
            self.inner.title(text, cwd, message, cancel)
        }
        fn work_item(
            &self,
            message: &str,
            cwd: &Path,
            hint: Option<&monocode_core::session_title::WorkItemHint>,
        ) -> Option<monocode_core::session_groups::WorkItem> {
            self.inner.work_item(message, cwd, hint)
        }
        fn worktree_branch(
            &self,
            text: monocode_core::session_title::TextModel,
            cwd: &Path,
            message: &str,
            cancel: Arc<AtomicBool>,
        ) -> Option<String> {
            self.inner.worktree_branch(text, cwd, message, cancel)
        }
        fn git_status(&self, cwd: &Path) -> Result<monocode_core::git::Snapshot, String> {
            self.inner.git_status(cwd)
        }
        fn github_star(&self) -> monocode_core::github_star::StarStatus {
            self.inner.github_star()
        }
        fn inbox_list(
            &self,
            service: &monocode_core::inbox::Service,
            projects: &[PathBuf],
            state: &monocode_core::inbox::ViewState,
        ) -> monocode_core::inbox::Snapshot {
            self.inner.inbox_list(service, projects, state)
        }
        fn sign_in(
            &self,
            kind: Kind,
            profile: &Profile,
            cancel: Arc<AtomicBool>,
        ) -> Result<(), String> {
            self.inner.sign_in(kind, profile, cancel)
        }
    }

    let _reset = ResetCli(Kind::Fx);
    let dir = crate::shell::scratch_dir::ScratchDir::new("settings-cli-save");
    let write_cli = |name: &str, model_id: &str, model_name: &str| {
        let path = dir.join(name);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"fx 1.0.0\"; exit 0; fi\necho '[{{\"id\":\"{model_id}\",\"name\":\"{model_name}\"}}]'\n"
        );
        std::fs::write(&path, script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    };
    let cli_one = write_cli("fx-one", "fx-alpha", "FX Alpha");
    let cli_two = write_cli("fx-two", "fx-beta", "FX Beta");

    cx.update(|cx| {
        crate::outside::install(
            Arc::new(FxCliOutside {
                inner: crate::outside::fake::Fake::default(),
            }),
            cx,
        );
    });
    let window = window(Section::Providers, cx);
    window
        .update(cx, |view, _, _| {
            view.discovery.reads_machine = true;
        })
        .unwrap();

    let save_path = |cx: &mut TestAppContext, cli: &Path| {
        window
            .update(cx, |view, w, cx| {
                view.open_management(super::management::Target::Cli(Kind::Fx), w, cx);
                let editor = view.management.editor.as_ref().unwrap();
                editor
                    .name
                    .update(cx, |input, cx| input.set_text(cli.to_string_lossy().into_owned(), cx));
                view.inspect_cli(Kind::Fx, true, cx);
            })
            .unwrap();
        cx.run_until_parked();
    };

    save_path(cx, &cli_one);
    assert_eq!(monocode_core::cli::configured(Kind::Fx), Some(cli_one.clone()));
    window
        .update(cx, |view, _, _| {
            assert_eq!(
                view.provider_models_for(Kind::Fx),
                vec![("fx-alpha".into(), "FX Alpha".into())]
            );
        })
        .unwrap();

    // Switching to a second fake CLI through the actual Save/refresh flow must
    // apply cli::configure, invalidate the core catalog cache, and load the new models.
    save_path(cx, &cli_two);
    assert_eq!(monocode_core::cli::configured(Kind::Fx), Some(cli_two.clone()));
    window
        .update(cx, |view, _, _| {
            assert_eq!(
                view.provider_models_for(Kind::Fx),
                vec![("fx-beta".into(), "FX Beta".into())]
            );
        })
        .unwrap();
}
