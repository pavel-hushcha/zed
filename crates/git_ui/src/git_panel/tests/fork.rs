//! Tests of what this fork adds to the Git panel. They live apart from the
//! panel's own tests so that changes to those do not collide with them.

use super::*;

#[gpui::test]
async fn test_click_opens_conflicted_file_instead_of_its_diff(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .git_panel
                    .get_or_insert_default()
                    .entry_primary_click_action = Some(GitPanelClickBehavior::FileDiff);
            })
        });
    });

    let (fs, project, workspace, panel, mut cx) = setup_git_panel_with_changes(
        cx,
        json!({
            ".git": {},
            "conflict.rs": "<<<<<<< ours\none\n=======\ntwo\n>>>>>>> theirs\n",
            "modified.rs": "changed\n",
        }),
        &[],
    )
    .await;
    fs.set_status_for_repo(
        path!("/project/.git").as_ref(),
        &[
            (
                "conflict.rs",
                UnmergedStatus {
                    first_head: UnmergedStatusCode::Updated,
                    second_head: UnmergedStatusCode::Updated,
                }
                .into(),
            ),
            ("modified.rs", StatusCode::Modified.worktree()),
        ],
    );
    fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
        for path in ["conflict.rs", "modified.rs"] {
            state
                .head_contents
                .insert(repo_path(path), "original\n".into());
            state
                .index_contents
                .insert(repo_path(path), "original\n".into());
        }
    })
    .expect("fake repository should exist");
    settle_git_panel(&project, &panel, &mut cx).await;
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });

    let click = |path: &str, cx: &mut VisualTestContext| {
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_entry = panel.entry_by_path(&repo_path(path));
            assert!(panel.selected_entry.is_some(), "{path} should be listed");
            panel.open_selected_entry_on_click(false, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx).expect("an item should open")
        })
    };

    let conflicted = click("conflict.rs", &mut cx);
    let editor = conflicted
        .downcast::<Editor>()
        .expect("a conflicted file should open in an editor of its own");
    editor.read_with(&cx, |editor, cx| {
        assert!(editor.buffer().read(cx).is_singleton());
    });

    let modified = click("modified.rs", &mut cx);
    assert!(
        modified.downcast::<SoloDiffView>().is_some(),
        "any other file should still open as a file diff"
    );
}

#[gpui::test]
async fn test_repository_list(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        "/root",
        json!({
            "project-a": { ".git": {}, "a.rs": "" },
            "project-b": { ".git": {}, "b.rs": "" },
            "project-c": { ".git": {}, "c.rs": "" },
        }),
    )
    .await;
    fs.set_status_for_repo(Path::new(path!("/root/project-a/.git")), &[]);
    fs.set_status_for_repo(Path::new(path!("/root/project-c/.git")), &[]);
    fs.set_status_for_repo(
        Path::new(path!("/root/project-b/.git")),
        &[("b.rs", StatusCode::Modified.worktree())],
    );

    let project = Project::test(
        fs.clone(),
        [
            Path::new(path!("/root/project-a")),
            Path::new(path!("/root/project-b")),
            Path::new(path!("/root/project-c")),
        ],
        cx,
    )
    .await;
    let repository = |name: &str, cx: &mut TestAppContext| {
        project.read_with(cx, |project, cx| {
            project
                .git_store()
                .read(cx)
                .repositories()
                .values()
                .find(|repository| repository.read(cx).work_directory_abs_path.ends_with(name))
                .cloned()
                .expect("repository should exist")
        })
    };
    let repository_a = repository("project-a", cx);
    let repository_c = repository("project-c", cx);
    repository_a.update(cx, |repository, cx| repository.set_as_active_repository(cx));

    let window_handle =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window_handle
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
    let panel = workspace.update_in(cx, GitPanel::new);
    cx.run_until_parked();

    // The active repository is listed even though it is clean, the clean
    // inactive one is not.
    panel.read_with(cx, |panel, cx| {
        assert_eq!(panel.repository_list_names(cx), ["project-a", "project-b"]);
    });

    fs.set_status_for_repo(
        Path::new(path!("/root/project-c/.git")),
        &[("c.rs", StatusCode::Modified.worktree())],
    );
    cx.run_until_parked();
    panel.read_with(cx, |panel, cx| {
        assert_eq!(
            panel.repository_list_names(cx),
            ["project-a", "project-b", "project-c"]
        );
    });

    fs.set_status_for_repo(Path::new(path!("/root/project-c/.git")), &[]);
    cx.run_until_parked();
    panel.update(cx, |panel, cx| {
        assert_eq!(panel.repository_list_names(cx), ["project-a", "project-b"]);
        panel.toggle_show_all_repositories(cx);
        assert_eq!(
            panel.repository_list_names(cx),
            ["project-a", "project-b", "project-c"]
        );
        assert!(panel.repository_list.show_all);
    });

    // How the list is shown is kept for the next time the workspace is opened.
    cx.run_until_parked();
    if workspace.read_with(cx, |workspace, _| {
        GitPanel::serialization_key(workspace).is_some()
    }) {
        let reopened = workspace.update_in(cx, GitPanel::new);
        cx.run_until_parked();
        reopened.read_with(cx, |panel, _| {
            assert!(panel.repository_list.show_all);
            assert!(!panel.repository_list.collapsed);
        });
    } else {
        panic!("the test workspace has no key to keep panel state under");
    }

    mount_git_panel(&workspace, &panel, cx);
    draw_panel_frames(cx);
    assert!(cx.debug_bounds("git-panel-repositories").is_some());
    let row = cx
        .debug_bounds("git-panel-repository-project-b")
        .expect("repository row should be rendered");
    let position = gpui::point(row.origin.x + px(12.), row.center().y);
    cx.simulate_mouse_move(position, None, Modifiers::none());
    cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    draw_panel_frames(cx);
    project.read_with(cx, |project, cx| {
        let active = project
            .active_repository(cx)
            .expect("a repository is active");
        assert!(
            active
                .read(cx)
                .work_directory_abs_path
                .ends_with("project-b")
        );
    });

    panel.update_in(cx, |panel, window, cx| {
        panel.activate_repository(&repository_c, window, cx);
        assert_eq!(panel.active_repository.as_ref(), Some(&repository_c));
    });
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        assert_eq!(project.active_repository(cx), Some(repository_c.clone()));
    });
}
