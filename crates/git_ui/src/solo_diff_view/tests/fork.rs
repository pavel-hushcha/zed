//! Tests of what this fork adds to the file diff. They live apart from the
//! view's own tests so that changes to those do not collide with them.

use super::*;
use gpui::UpdateGlobal as _;

#[gpui::test]
async fn test_solo_diff_view_opens_its_file(cx: &mut TestAppContext) {
    use git::repository::repo_path;
    use git::status::StatusCode;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    init_test(cx);
    let fs = project::FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/project"),
        serde_json::json!({
            ".git": {},
            "file.rs": "one\ntwo\nthree\n",
        }),
    )
    .await;
    fs.set_status_for_repo(
        Path::new(path!("/project/.git")),
        &[("file.rs", StatusCode::Modified.worktree())],
    );
    fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
        state
            .head_contents
            .insert(repo_path("file.rs"), "one\nthree\n".into());
        state
            .index_contents
            .insert(repo_path("file.rs"), "one\nthree\n".into());
    })
    .expect("fake repository should exist");

    let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    cx.read(|cx| {
        project
            .read(cx)
            .worktrees(cx)
            .next()
            .unwrap()
            .read(cx)
            .as_local()
            .unwrap()
            .scan_complete()
    })
    .await;
    cx.run_until_parked();

    let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
    let entry = GitStatusEntry {
        repo_path: repo_path("file.rs"),
        status: StatusCode::Modified.worktree(),
        staging: git::status::StageStatus::Unstaged,
        diff_stat: None,
    };
    let workspace_handle = workspace.downgrade();
    let view = cx
        .update(|window, cx| {
            SoloDiffView::open_or_focus(
                entry,
                repository,
                DiffBase::Head,
                workspace_handle,
                window,
                cx,
            )
        })
        .await
        .expect("the diff should open");
    cx.run_until_parked();

    view.update_in(cx, |view, window, cx| {
        // The path is not a breadcrumb any more, it is the button in front of them.
        let (segments, _) = Item::breadcrumbs(view, cx).expect("breadcrumbs");
        assert!(segments.is_empty());
        assert!(view.breadcrumb_prefix(window, cx).is_some());
        view.open_file(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(cx, |workspace, cx| {
        let active_item = workspace.active_item(cx).expect("an item is active");
        let editor = active_item
            .downcast::<Editor>()
            .expect("the file should open in an editor of its own");
        assert_eq!(editor.read(cx).text(cx), "one\ntwo\nthree\n");
        assert!(editor.read(cx).buffer().read(cx).is_singleton());
    });
}

#[gpui::test]
async fn test_solo_diff_view_saves_edits(cx: &mut TestAppContext) {
    use git::repository::repo_path;
    use git::status::StatusCode;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    init_test(cx);
    let fs = project::FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/project"),
        serde_json::json!({
            ".git": {},
            "file.rs": "one\ntwo\nthree\n",
        }),
    )
    .await;
    fs.set_status_for_repo(
        Path::new(path!("/project/.git")),
        &[("file.rs", StatusCode::Modified.worktree())],
    );
    fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
        state
            .head_contents
            .insert(repo_path("file.rs"), "one\nthree\n".into());
        state
            .index_contents
            .insert(repo_path("file.rs"), "one\nthree\n".into());
    })
    .expect("fake repository should exist");

    let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    cx.read(|cx| {
        project
            .read(cx)
            .worktrees(cx)
            .next()
            .unwrap()
            .read(cx)
            .as_local()
            .unwrap()
            .scan_complete()
    })
    .await;
    cx.run_until_parked();

    let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
    let entry = GitStatusEntry {
        repo_path: repo_path("file.rs"),
        status: StatusCode::Modified.worktree(),
        staging: git::status::StageStatus::Unstaged,
        diff_stat: None,
    };
    let workspace_handle = workspace.downgrade();
    let view = cx
        .update(|window, cx| {
            SoloDiffView::open_or_focus(
                entry,
                repository,
                DiffBase::Head,
                workspace_handle,
                window,
                cx,
            )
        })
        .await
        .expect("the diff should open");
    cx.run_until_parked();

    let buffer = view.read_with(cx, |view, cx| {
        view.editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .buffer()
            .read(cx)
            .all_buffers()
            .into_iter()
            .find(|buffer| buffer.read(cx).file().is_some())
            .expect("the diff should show the file's own buffer")
    });
    view.read_with(cx, |view, cx| assert!(!Item::is_dirty(view, cx)));

    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "zero\n")], None, cx));
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(Item::is_dirty(view, cx), "an edit should mark the view");
    });

    // Saving everything that was edited includes the diff.
    cx.dispatch_action(workspace::SaveAll { save_intent: None });
    cx.run_until_parked();
    assert_eq!(
        fs::Fs::load(fs.as_ref(), Path::new(path!("/project/file.rs")))
            .await
            .unwrap(),
        "zero\none\ntwo\nthree\n"
    );
    view.read_with(cx, |view, cx| assert!(!Item::is_dirty(view, cx)));

    // With autosave after a delay, an edit is written without being asked for.
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.autosave = Some(settings::AutosaveSetting::AfterDelay {
                    milliseconds: 500.into(),
                });
            })
        });
    });
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "minus one\n")], None, cx)
    });
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(600));
    cx.run_until_parked();
    assert_eq!(
        fs::Fs::load(fs.as_ref(), Path::new(path!("/project/file.rs")))
            .await
            .unwrap(),
        "minus one\nzero\none\ntwo\nthree\n"
    );

    // The file changes on disk under an unsaved edit, as when an agent writes
    // to it. Discarding the edit takes what is on disk.
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.autosave = Some(settings::AutosaveSetting::Off);
            })
        });
    });
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "mine\n")], None, cx));
    fs::Fs::save(
        fs.as_ref(),
        Path::new(path!("/project/file.rs")),
        &"theirs\n".into(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(
            Item::has_conflict(view, cx),
            "the view should report the conflict"
        );
    });
    view.update_in(cx, |view, window, cx| {
        view.reload(project.clone(), window, cx)
    })
    .await
    .expect("reloading should succeed");
    cx.run_until_parked();
    buffer.read_with(cx, |buffer, _| assert_eq!(buffer.text(), "theirs\n"));
    view.read_with(cx, |view, cx| {
        assert!(!Item::is_dirty(view, cx));
        assert!(!Item::has_conflict(view, cx));
    });
}
