//! The list of repositories at the top of the Git panel, shown for projects
//! that contain more than one repository.

use super::{GitPanel, RemoteOperationKind};
use db::kvp::KeyValueStore;
use git::repository::{Branch, UpstreamTracking, UpstreamTrackingStatus};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use project::git_store::{GitStoreEvent, Repository, RepositoryEvent};
use serde::{Deserialize, Serialize};
use ui::{
    ButtonCommon as _, Clickable as _, Color, Disableable as _, Disclosure, FluentBuilder as _,
    IconButton, IconName, IconSize, Label, LabelCommon as _, LabelSize, Toggleable as _, Tooltip,
    VisibleOnHover as _, h_flex, prelude::ActiveTheme as _, rems, v_flex,
};
use util::ResultExt as _;

/// How the list is shown. Kept per workspace, apart from the rest of the
/// panel's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RepositoryListState {
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub show_all: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RepositoryState {
    changes: usize,
    ahead: u32,
    behind: u32,
}

impl RepositoryState {
    fn of(repository: &Repository) -> Self {
        let (ahead, behind) = tracking_of(repository.branch.as_ref());
        Self {
            changes: repository.status_summary().count,
            ahead,
            behind,
        }
    }

    /// Whether there is something to commit, push or pull in the repository.
    fn needs_attention(&self) -> bool {
        self.changes > 0 || self.ahead > 0 || self.behind > 0
    }
}

fn tracking_of(branch: Option<&Branch>) -> (u32, u32) {
    match branch.and_then(|branch| branch.upstream.as_ref()) {
        Some(upstream) => match upstream.tracking {
            UpstreamTracking::Tracked(UpstreamTrackingStatus { ahead, behind }) => (ahead, behind),
            UpstreamTracking::Gone => (0, 0),
        },
        None => (0, 0),
    }
}

struct RepositoryRow {
    repository: Entity<Repository>,
    name: SharedString,
    branch: Option<SharedString>,
    state: RepositoryState,
    is_active: bool,
    is_svn: bool,
}

impl GitPanel {
    fn repository_list_key(&self, cx: &App) -> Option<String> {
        let key = self
            .workspace
            .read_with(cx, |workspace, _| Self::serialization_key(workspace))
            .ok()
            .flatten()?;
        Some(format!("{key}-repository-list"))
    }

    /// Brings back how the list was shown the last time, and keeps the list
    /// current: it shows the state of every repository, not just the active one.
    pub(super) fn restore_repository_list(&mut self, cx: &mut Context<Self>) {
        let git_store = self.project.read(cx).git_store().clone();
        cx.subscribe(&git_store, |_, _, event, cx| {
            if let GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged,
                _,
            ) = event
            {
                cx.notify();
            }
        })
        .detach();

        let kvp = KeyValueStore::global(cx);
        cx.spawn(async move |this, cx| {
            // The panel is created while its workspace is being updated, so the
            // workspace can only be asked for the key afterwards.
            let key = this
                .update(cx, |this, cx| this.repository_list_key(cx))
                .ok()
                .flatten()?;
            let stored = cx
                .background_spawn(async move { kvp.read_kvp(&key) })
                .await
                .log_err()
                .flatten()?;
            let state = serde_json::from_str::<RepositoryListState>(&stored).log_err()?;
            this.update(cx, |this, cx| {
                this.repository_list = state;
                cx.notify();
            })
            .ok()
        })
        .detach();
    }

    fn save_repository_list(&self, cx: &mut Context<Self>) {
        let Some(key) = self.repository_list_key(cx) else {
            return;
        };
        let Some(state) = serde_json::to_string(&self.repository_list).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(async move { kvp.write_kvp(key, state).await.log_err() })
            .detach();
    }

    /// The rows of the repository list and the number of repositories in the
    /// project. A repository with nothing to commit, push or pull is left out
    /// unless it is the active one or all repositories were asked for.
    fn repository_rows(&self, cx: &App) -> (Vec<RepositoryRow>, usize) {
        let git_store = self.project.read(cx).git_store().read(cx);
        let display_names = git_store.display_names(cx);
        let repositories = git_store.repositories();
        let total = repositories.len();
        let mut rows = repositories
            .iter()
            .filter_map(|(id, repository_entity)| {
                let repository = repository_entity.read(cx);
                let state = RepositoryState::of(repository);
                let is_active = self.active_repository.as_ref() == Some(repository_entity);
                if !(self.repository_list.show_all || is_active || state.needs_attention()) {
                    return None;
                }
                Some(RepositoryRow {
                    repository: repository_entity.clone(),
                    name: display_names
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| repository.display_name()),
                    branch: repository
                        .branch
                        .as_ref()
                        .map(|branch| SharedString::from(branch.name().to_owned())),
                    state,
                    is_active,
                    is_svn: repository.is_svn(),
                })
            })
            .collect::<Vec<_>>();
        rows.sort_by_cached_key(|row| row.name.to_lowercase());
        (rows, total)
    }

    #[cfg(test)]
    pub(super) fn repository_list_names(&self, cx: &App) -> Vec<String> {
        self.repository_rows(cx)
            .0
            .into_iter()
            .map(|row| row.name.to_string())
            .collect()
    }

    fn toggle_repository_list(&mut self, cx: &mut Context<Self>) {
        self.repository_list.collapsed = !self.repository_list.collapsed;
        self.save_repository_list(cx);
        cx.notify();
    }

    pub(super) fn toggle_show_all_repositories(&mut self, cx: &mut Context<Self>) {
        self.repository_list.show_all = !self.repository_list.show_all;
        self.save_repository_list(cx);
        cx.notify();
    }

    pub(super) fn activate_repository(
        &mut self,
        repository: &Entity<Repository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_repository.as_ref() == Some(repository) {
            return;
        }
        repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        // The store announces the change as well, but a remote operation started
        // by the same click has to run on this repository rather than the previous one.
        self.schedule_update(window, cx);
    }

    fn run_in_repository(
        &mut self,
        repository: &Entity<Repository>,
        operation: RemoteOperationKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_repository(repository, window, cx);
        match operation {
            RemoteOperationKind::Fetch => self.fetch(true, window, cx),
            RemoteOperationKind::Pull => self.pull(false, window, cx),
            RemoteOperationKind::Push => self.push(false, false, window, cx),
        }
    }

    pub(super) fn render_repository_list(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (rows, total) = self.repository_rows(cx);
        if total < 2 {
            return None;
        }
        let collapsed = self.repository_list.collapsed;
        let show_all = self.repository_list.show_all;
        let can_use_remote = self.can_push_and_pull(cx) && self.pending_remote_operation.is_none();
        let shown = rows.len();

        let header = h_flex()
            .id("git-panel-repositories-header")
            .w_full()
            .px_1()
            .gap_1()
            .justify_between()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| this.toggle_repository_list(cx)))
            .child(
                h_flex()
                    .gap_1()
                    .child(Disclosure::new(
                        "git-panel-repositories-disclosure",
                        !collapsed,
                    ))
                    .child(
                        Label::new("Repositories")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(if shown == total {
                            format!("{total}")
                        } else {
                            format!("{shown} of {total}")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Placeholder),
                    ),
            )
            .child(
                IconButton::new("git-panel-show-all-repositories", IconName::Eye)
                    .icon_size(IconSize::Small)
                    .toggle_state(show_all)
                    .tooltip(Tooltip::text(if show_all {
                        "Show Only Repositories With Changes"
                    } else {
                        "Show All Repositories"
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_show_all_repositories(cx);
                    })),
            );

        let list =
            (!collapsed).then(|| {
                v_flex()
                    .id("git-panel-repositories")
                    .debug_selector(|| "git-panel-repositories".into())
                    .w_full()
                    .max_h(rems(12.))
                    .overflow_y_scroll()
                    .children(rows.into_iter().enumerate().map(|(index, row)| {
                        self.render_repository_row(index, row, can_use_remote, cx)
                    }))
            });

        Some(
            v_flex()
                .w_full()
                .flex_none()
                .py_0p5()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(header)
                .children(list)
                .into_any_element(),
        )
    }

    fn render_repository_row(
        &self,
        index: usize,
        row: RepositoryRow,
        can_use_remote: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = SharedString::from(format!("git-panel-repository-{index}"));
        let RepositoryRow {
            repository,
            name,
            branch,
            state,
            is_active,
            is_svn,
        } = row;
        let selected_background = cx.theme().colors().ghost_element_selected;
        let hover_background = cx.theme().colors().ghost_element_hover;

        let remote_button = |id: &'static str,
                             icon: IconName,
                             tooltip: &'static str,
                             operation: RemoteOperationKind,
                             cx: &mut Context<Self>| {
            let repository = repository.clone();
            IconButton::new((id, index), icon)
                .icon_size(IconSize::Small)
                .disabled(!can_use_remote)
                .visible_on_hover(group.clone())
                .tooltip(Tooltip::text(tooltip))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.run_in_repository(&repository, operation, window, cx);
                }))
        };

        let buttons = h_flex()
            .flex_none()
            .child(remote_button(
                "repository-fetch",
                IconName::ArrowCircle,
                if is_svn { "Check for Updates" } else { "Fetch" },
                RemoteOperationKind::Fetch,
                cx,
            ))
            .child(remote_button(
                "repository-pull",
                IconName::ArrowDown,
                if is_svn { "Update" } else { "Pull" },
                RemoteOperationKind::Pull,
                cx,
            ))
            .when(!is_svn, |this| {
                this.child(remote_button(
                    "repository-push",
                    IconName::ArrowUp,
                    "Push",
                    RemoteOperationKind::Push,
                    cx,
                ))
            });

        h_flex()
            .id(("git-panel-repository", index))
            .group(group.clone())
            .debug_selector({
                let name = name.clone();
                move || format!("git-panel-repository-{name}")
            })
            .w_full()
            .h(rems(1.5))
            .pl_2()
            .pr_1()
            .gap_1p5()
            .cursor_pointer()
            .when(is_active, |this| this.bg(selected_background))
            .hover(|style| style.bg(hover_background))
            .on_click(cx.listener({
                let repository = repository.clone();
                move |this, _, window, cx| this.activate_repository(&repository, window, cx)
            }))
            .child(
                Label::new(name)
                    .size(LabelSize::Small)
                    .single_line()
                    .truncate(),
            )
            .when_some(branch, |this, branch| {
                this.child(
                    h_flex().min_w_0().flex_1().child(
                        Label::new(branch)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .single_line()
                            .truncate(),
                    ),
                )
            })
            .child(
                h_flex()
                    .flex_none()
                    .ml_auto()
                    .gap_1()
                    .when(state.behind > 0, |this| {
                        this.child(
                            Label::new(format!("↓{}", state.behind))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(state.ahead > 0, |this| {
                        this.child(
                            Label::new(format!("↑{}", state.ahead))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(state.changes > 0, |this| {
                        this.child(
                            Label::new(format!("{}", state.changes))
                                .size(LabelSize::Small)
                                .color(Color::Modified),
                        )
                    })
                    .child(buttons),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repository_needs_attention() {
        assert!(!RepositoryState::default().needs_attention());
        for state in [
            RepositoryState {
                changes: 1,
                ..Default::default()
            },
            RepositoryState {
                ahead: 1,
                ..Default::default()
            },
            RepositoryState {
                behind: 2,
                ..Default::default()
            },
        ] {
            assert!(state.needs_attention(), "{state:?}");
        }
    }
}
