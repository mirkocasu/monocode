use super::*;
use crate::shell::scratch_dir::ScratchDir;
use gpui::{EntityInputHandler, TestAppContext};

#[gpui::test]
fn replace_is_one_undo_and_autosave_formats_with_original_encoding(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("editor-parity.json");
    let original = "\u{feff}{\"word\":\"hello\",\"other\":\"hello\"}\r\n";
    std::fs::write(&path, original).unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.open_search(w, cx);
            e.replace_open = true;
            e.search.update(cx, |i, cx| i.set_text("hello".into(), cx));
            e.replacement
                .update(cx, |i, cx| i.set_text("world".into(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.matches.len(), 2);
            e.replace_matches(true, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    window
        .update(cx, |e, w, cx| {
            assert!(e.dirty);
            e.dismiss_search(w, cx);
            w.dispatch_action(Box::new(input::Undo), cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            assert!(!e.dirty);
            e.open_search(w, cx);
            e.find_matches(cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.matches.len(), 2);
            e.replace_matches(true, cx);
        })
        .unwrap();
    cx.run_until_parked();
    cx.update(|cx| cx.update_global::<crate::settings::Preferences, _>(|p, _| p.autosave = true));
    cx.run_until_parked();
    cx.executor()
        .advance_clock(AUTOSAVE_DELAY - Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}{ \"word\": \"world\", \"other\": \"world\" }\r\n"
    );
    window
        .update(cx, |e, _, _| assert!(!e.dirty && !e.saving))
        .unwrap();
}

#[gpui::test]
fn autosave_refuses_external_edits_even_before_the_file_poll(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("autosave-conflict.txt");
    std::fs::write(&path, "original\n").unwrap();
    cx.update(|cx| {
        cx.set_global(crate::settings::Preferences::from(
            monocode_core::prefs_schema::Preferences {
                autosave: true,
                ..Default::default()
            },
        ))
    });
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.input
                .update(cx, |i, cx| i.replace_text_in_range(None, "draft ", w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    std::fs::write(&path, "external\n").unwrap();
    cx.executor().advance_clock(AUTOSAVE_DELAY);
    cx.run_until_parked();
    window
        .update(cx, |e, _, _| {
            assert!(e.dirty);
            assert!(e.notice.as_ref().unwrap().contains("changed on disk"));
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "external\n");
}

#[gpui::test]
fn saving_a_clean_file_still_applies_the_format_on_save_preference(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("clean-format.json");
    std::fs::write(&path, "{\"value\":1}").unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert!(!e.dirty);
            e.save(cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{ \"value\": 1 }\n"
    );
}

fn open(cx: &mut TestAppContext, path: &std::path::Path) -> gpui::WindowHandle<FileEditor> {
    let file = path.to_string_lossy().into_owned();
    cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let root = path.parent().unwrap().to_string_lossy().into_owned();
            let git = cx.new(|cx| ProjectGit::new(root, cx));
            cx.new(|cx| FileEditor::new(file, git, cx))
        })
        .unwrap()
    })
}

#[gpui::test]
fn a_save_whose_text_was_replaced_by_a_load_fails_and_ends(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("save-swap.txt");
    std::fs::write(&path, "text\n").unwrap();
    cx.update(|cx| {
        cx.set_global(crate::settings::Preferences::from(
            monocode_core::prefs_schema::Preferences {
                format_on_save: false,
                ..Default::default()
            },
        ))
    });
    let window = open(cx, &path);
    cx.run_until_parked();
    let failed = std::rc::Rc::new(std::cell::Cell::new(false));
    let editor = window.root(cx).unwrap();
    let _events = cx.update(|cx| {
        let failed = failed.clone();
        cx.subscribe(&editor, move |_, event: &FileEvent, _| {
            if matches!(event, FileEvent::SaveFailed) {
                failed.set(true);
            }
        })
    });
    window
        .update(cx, |e, _, cx| {
            e.save(cx);
            let png = include_bytes!("../../assets/monocode.png").to_vec();
            let image = Document::Image {
                original_size: png.len(),
                bytes: png,
                format: "png",
                width: 1,
                height: 1,
            };
            e.show(media::prepare(image).unwrap(), false, cx);
        })
        .unwrap();
    cx.run_until_parked();
    window.update(cx, |e, _, _| assert!(!e.saving)).unwrap();
    assert!(failed.get());
}

#[gpui::test]
fn polls_of_an_unchanged_file_notify_nobody_and_loads_switch_modes(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("modes.bin");
    let window = open(cx, &path);
    cx.run_until_parked();
    let editor = window.root(cx).unwrap();
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let events = std::rc::Rc::new(std::cell::Cell::new(0));
    let _watch = cx.update(|cx| {
        let (notified, events) = (notified.clone(), events.clone());
        (
            cx.observe(&editor, move |_, _| notified.set(notified.get() + 1)),
            cx.subscribe(&editor, move |_, _: &FileEvent, _| {
                events.set(events.get() + 1)
            }),
        )
    });
    let poll = |cx: &mut TestAppContext, force: bool| {
        window.update(cx, |e, _, cx| e.load(force, cx)).unwrap();
        cx.run_until_parked();
    };
    let body = |cx: &mut TestAppContext| {
        window
            .update(cx, |e, _, cx| match &e.body {
                Body::Opening => "opening".to_string(),
                Body::Text(_) => format!("text {}", e.input.read(cx).text()),
                Body::Media { preview, .. } if preview.read(cx).is_image() => "image".into(),
                Body::Media { .. } => "media".into(),
                Body::Unsupported(_) => "unsupported".into(),
                Body::Failed(_) => "failed".into(),
            })
            .unwrap()
    };
    assert_eq!(body(cx), "failed");
    poll(cx, false);
    assert_eq!((notified.get(), events.get()), (0, 0));

    std::fs::write(&path, [0u8, 159, 146, 150]).unwrap();
    poll(cx, false);
    assert_eq!(body(cx), "unsupported");
    notified.set(0);
    poll(cx, false);
    // A read error leaves the placeholder that is up.
    poll(cx, false);
    assert_eq!(body(cx), "unsupported");
    assert_eq!((notified.get(), events.get()), (0, 0));

    std::fs::write(&path, "first\n").unwrap();
    poll(cx, false);
    assert_eq!(body(cx), "text first\n");
    std::fs::write(&path, include_bytes!("../../assets/monocode.png")).unwrap();
    poll(cx, false);
    assert_eq!(body(cx), "image");
    notified.set(0);
    poll(cx, false);
    poll(cx, false);
    assert_eq!(body(cx), "image");
    assert_eq!((notified.get(), events.get()), (0, 0));
    window
        .update(cx, |e, _, _| assert_eq!(e.notice, None))
        .unwrap();

    std::fs::write(&path, "again\n").unwrap();
    poll(cx, true);
    assert_eq!(body(cx), "text again\n");
    window
        .update(cx, |e, _, cx| {
            assert!(!e.dirty);
            assert!(e.media().is_none());
            assert!(e.input.read(cx).text().as_ref() == "again\n");
        })
        .unwrap();
}

#[gpui::test]
fn autosave_waits_for_composition_without_rearming_its_timer(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("ime-save.txt");
    std::fs::write(&path, "a\n").unwrap();
    cx.update(|cx| {
        cx.set_global(crate::settings::Preferences::from(
            monocode_core::prefs_schema::Preferences {
                autosave: true,
                format_on_save: false,
                ..Default::default()
            },
        ))
    });
    let window = open(cx, &path);
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.input.update(cx, |i, cx| {
                i.replace_and_mark_text_in_range(None, "か", None, w, cx)
            })
        })
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(AUTOSAVE_DELAY);
    cx.run_until_parked();
    window
        .update(cx, |e, _, _| {
            assert!(e.autosave_waiting);
            assert!(e.autosave.is_none(), "no timer runs during composition");
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\n");
    window
        .update(cx, |e, w, cx| {
            e.input.update(cx, |i, cx| i.unmark_text(w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(AUTOSAVE_DELAY);
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "かa\n");
}

#[gpui::test]
fn quick_edits_share_one_analysis_pass_after_the_one_in_flight(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("passes.rs");
    std::fs::write(&path, "fn a() {}\n").unwrap();
    let window = open(cx, &path);
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.analysis_passes = 0;
            for _ in 0..5 {
                e.input
                    .update(cx, |i, cx| i.replace_text_in_range(None, "x", w, cx));
            }
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.analysis_passes, 2);
            assert!(e.analysis.is_none());
            let input = e.input.read(cx);
            assert!(input.text().starts_with("xxxxx"));
            assert!(!input.editor_analysis().tokens.is_empty());
        })
        .unwrap();
}

#[gpui::test]
fn a_long_hidden_tab_lets_go_of_its_parse(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("hidden.rs");
    std::fs::write(&path, "fn a() {}\n").unwrap();
    let window = open(cx, &path);
    window
        .update(cx, |e, _, cx| e.set_visible(true, cx))
        .unwrap();
    cx.run_until_parked();
    let parsed = |cx: &mut TestAppContext| {
        window
            .update(cx, |e, _, _| e.syntax.lock().unwrap().is_some())
            .unwrap()
    };
    assert!(parsed(cx));
    window
        .update(cx, |e, _, cx| e.set_visible(false, cx))
        .unwrap();
    cx.executor().advance_clock(RELEASE_HIDDEN / 2);
    cx.run_until_parked();
    assert!(parsed(cx));
    cx.executor().advance_clock(RELEASE_HIDDEN);
    cx.run_until_parked();
    assert!(!parsed(cx));
}

#[gpui::test]
fn a_poll_of_an_unreadable_file_leaves_its_actions_up(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("unreadable.txt");
    let window = open(cx, &path);
    let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    assert!(cx.debug_bounds("retry-file").is_some());
    // A frame drawn while the poll reads; the read fails the same way, which
    // draws nothing new.
    window
        .update(cx, |e, _, cx| {
            e.load(false, cx);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    assert!(cx.debug_bounds("retry-file").is_some());
}

#[gpui::test]
fn find_searches_once_as_it_opens_and_only_for_a_query(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("find-once.txt");
    std::fs::write(&path, "alpha beta alpha\n").unwrap();
    let window = open(cx, &path);
    cx.run_until_parked();
    let searches = |cx: &mut TestAppContext| window.update(cx, |e, _, _| e.searches).unwrap();
    window
        .update(cx, |e, w, cx| {
            e.input.update(cx, |i, cx| i.select_range(0..5, cx));
            e.open_search(w, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(searches(cx), 1, "the selection becomes the query once");
    window
        .update(cx, |e, w, cx| {
            assert_eq!(e.matches.len(), 2);
            e.dismiss_search(w, cx);
            e.input.update(cx, |i, cx| i.select_range(0..0, cx));
            e.open_search(w, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(searches(cx), 2, "the kept query is searched again");
    window
        .update(cx, |e, _, cx| {
            assert_eq!(e.matches.len(), 2);
            e.search.update(cx, |i, cx| i.set_text(String::new(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |e, w, cx| {
            e.dismiss_search(w, cx);
            e.input.update(cx, |i, cx| i.select_range(0..0, cx));
            e.open_search(w, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(searches(cx), 3, "an empty query is not searched on opening");
}

#[gpui::test]
fn the_diff_state_reaches_the_input_without_a_frame(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    cx.skip_drawing();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new_deferred("/work/unread.rs".into(), git, cx))
        })
        .unwrap()
    });
    let diff = |cx: &mut TestAppContext| {
        window
            .update(cx, |editor, _, cx| editor.input.read(cx).editor_diff())
            .unwrap()
    };
    assert_eq!(diff(cx), Some((false, true)));
    window
        .update(cx, |editor, _, cx| editor.set_show_diff(true, cx))
        .unwrap();
    assert_eq!(diff(cx), Some((true, true)));
    window
        .update(cx, |editor, _, cx| {
            editor.git_staged = true;
            editor.push_diff_state(cx);
        })
        .unwrap();
    assert_eq!(
        diff(cx),
        Some((true, false)),
        "a staged file cannot be staged"
    );
}

#[gpui::test]
fn a_small_svg_is_rendered_at_the_width_its_pane_shows(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor");
    let path = scratch.join("icon.svg");
    std::fs::write(
        &path,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><rect width="24" height="24" fill="red"/></svg>"#,
    )
    .unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| {
            let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
            cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), git, cx))
        })
        .unwrap()
    });
    for _ in 0..3 {
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
        })
        .unwrap();
    }
    cx.run_until_parked();
    let (rendered, shown) = window
        .update(cx, |editor, _, _| {
            (
                editor
                    .svg_preview
                    .as_ref()
                    .map(|image| image.size(0).width.0),
                editor.svg_wanted.get(),
            )
        })
        .unwrap();
    // 24 units drawn at twice their size would be 48px; the pane is far wider.
    assert!(shown >= 256, "the pane reported no width");
    assert_eq!(rendered, Some(shown as i32));
}

#[gpui::test]
fn toggling_preview_mode_updates_global_without_notifying_other_editors(cx: &mut TestAppContext) {
    let dir = ScratchDir::new("editor-preview");
    let md_path = dir.join("doc.md");
    let txt_path = dir.join("notes.txt");
    std::fs::write(&md_path, "# Title\n").unwrap();
    std::fs::write(&txt_path, "hello\n").unwrap();
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let (md_editor, txt_editor, window) = {
        let mut editors = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(dir.to_string_lossy().into_owned(), cx));
                let md = cx.new(|cx| {
                    FileEditor::new(md_path.to_string_lossy().into_owned(), git.clone(), cx)
                });
                let txt =
                    cx.new(|cx| FileEditor::new(txt_path.to_string_lossy().into_owned(), git, cx));
                editors = Some((md.clone(), txt));
                md
            })
            .unwrap()
        });
        let (md, txt) = editors.unwrap();
        (md, txt, window)
    };
    cx.run_until_parked();
    let txt_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let _sub = {
        let count = txt_notifies.clone();
        cx.update(|cx| {
            cx.observe(&txt_editor, move |_, _| {
                count.set(count.get() + 1);
            })
        })
    };
    assert_eq!(
        cx.read(crate::settings::Preferences::view_mode_in),
        crate::settings::FileViewMode::Preview
    );
    window
        .update(cx, |e, w, cx| {
            e.toggle_preview(w, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.read(crate::settings::Preferences::view_mode_in),
        crate::settings::FileViewMode::Source
    );
    assert_eq!(
        txt_notifies.get(),
        0,
        "toggling preview mode must not re-notify unrelated open editors"
    );
    md_editor.update(cx, |e, cx| e.toggle_word_wrap(cx));
    cx.run_until_parked();
    assert!(!cx.read(crate::settings::Preferences::word_wrap_in));
    assert_eq!(
        txt_notifies.get(),
        1,
        "word wrap change reaches the other editor"
    );
    assert!(!txt_editor.read_with(cx, |e, cx| e.input.read(cx).word_wrap()));
}

#[gpui::test]
fn deleted_file_card_shows_copy_and_retry_feedback(cx: &mut TestAppContext) {
    let scratch = ScratchDir::new("editor-deleted-card");
    let path = scratch.join("deleted.txt");
    let window = open(cx, &path);
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    assert!(visual.debug_bounds("retry-file").is_some());
    assert!(visual.debug_bounds("copy-file-path").is_some());
    assert!(visual.debug_bounds("retry-file-feedback").is_none());

    // Copy path writes to clipboard and shows temporary "Copied" feedback.
    let copy_center = visual.debug_bounds("copy-file-path").unwrap().center();
    visual.simulate_click(copy_center, Default::default());
    visual.run_until_parked();
    assert_eq!(
        visual
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
    window
        .read_with(visual, |e, _| assert!(e.copied_path.is_shown(&())))
        .unwrap();
    visual
        .executor()
        .advance_clock(Duration::from_millis(1600));
    visual.run_until_parked();
    window
        .read_with(visual, |e, _| assert!(!e.copied_path.is_shown(&())))
        .unwrap();

    // Background poll with the same failure stays quiet; explicit Retry gives feedback.
    window.update(visual, |e, _, cx| e.load(false, cx)).unwrap();
    visual.run_until_parked();
    assert!(visual.debug_bounds("retry-file-feedback").is_none());

    let retry_center = visual.debug_bounds("retry-file").unwrap().center();
    visual.simulate_click(retry_center, Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(visual.debug_bounds("retry-file-feedback").is_some());
    visual
        .executor()
        .advance_clock(Duration::from_millis(1600));
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(visual.debug_bounds("retry-file-feedback").is_none());
}
