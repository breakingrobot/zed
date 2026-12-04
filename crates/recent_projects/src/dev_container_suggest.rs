use db::kvp::KeyValueStore;
use dev_container::{find_configs_in_snapshot, find_repository_configurations};
use gpui::{App, SharedString, Window};
use project::{Project, WorktreeId};
use std::path::Path;
use std::sync::LazyLock;
use ui::Tooltip;
use ui::prelude::*;
use util::ResultExt;
use util::rel_path::RelPath;
use workspace::Workspace;

use crate::{RemoteServerProjects, remote_servers::repository_remote_urls};
use workspace::notifications::NotificationId;
use workspace::notifications::simple_message_notification::MessageNotification;
use worktree::UpdatedEntriesSet;

const DEV_CONTAINER_SUGGEST_KEY: &str = "dev_container_suggest_dismissed";

fn devcontainer_dir_path() -> &'static RelPath {
    static PATH: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".devcontainer").expect("valid path"));
    *PATH
}

fn devcontainer_json_path() -> &'static RelPath {
    static PATH: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".devcontainer.json").expect("valid path"));
    *PATH
}

fn project_devcontainer_key(project_path: &str) -> String {
    format!("{}_{}", DEV_CONTAINER_SUGGEST_KEY, project_path)
}

/// Returns the path used to remember the user's "Don't Show Again" choice for a
/// worktree's dev container suggestion. This is keyed on the repository's common
/// Git directory rather than the worktree's own path, so that dismissing the
/// suggestion in one git worktree also suppresses it in sibling worktrees of the
/// same repository. Falls back to the worktree path when it isn't part of a Git
/// repository.
fn dismiss_path_for_worktree(
    project: &gpui::Entity<Project>,
    worktree_abs_path: &Path,
    cx: &App,
) -> String {
    let common_dir = project
        .read(cx)
        .repositories(cx)
        .values()
        .filter_map(|repo| {
            let repo = repo.read(cx);
            let work_dir = repo.work_directory_abs_path.clone();
            // The folder opened in Zed isn't necessarily the repo root; it may be
            // a subdirectory of it, e.g. opening `~/code/myrepo/backend` when the
            // repo lives at `~/code/myrepo`. So match any repo whose work directory
            // contains the folder. Nested repos can produce multiple matches, e.g.
            // opening `~/code/myrepo/vendor/lib` where `vendor/lib` is a submodule
            // matches both `myrepo` and the submodule; `max_by_key` then picks the
            // innermost match (the submodule), which the folder actually belongs to.
            worktree_abs_path
                .starts_with(work_dir.as_ref())
                .then(|| (work_dir.as_os_str().len(), repo.common_dir_abs_path.clone()))
        })
        .max_by_key(|(work_dir_len, _)| *work_dir_len)
        .map(|(_, common_dir)| common_dir);

    match common_dir {
        Some(common_dir) => common_dir.to_string_lossy().to_string(),
        None => worktree_abs_path.to_string_lossy().to_string(),
    }
}

pub fn suggest_on_worktree_updated(
    workspace: &mut Workspace,
    worktree_id: WorktreeId,
    updated_entries: &UpdatedEntriesSet,
    project: &gpui::Entity<Project>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace.open_in_dev_container() {
        open_dev_container_from_cli(workspace, window, cx);
        return;
    }

    let devcontainer_updated = updated_entries.iter().any(|(path, _, _)| {
        path.as_ref() == devcontainer_dir_path() || path.as_ref() == devcontainer_json_path()
    });

    if !devcontainer_updated {
        return;
    }

    suggest_for_worktree(worktree_id, project, window, cx);
}

pub fn suggest_after_initial_scans(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let scans_complete = workspace.worktree_scans_complete(cx);
    cx.spawn_in(window, async move |workspace, cx| {
        scans_complete.await;
        workspace.update_in(cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let worktree_ids: Vec<WorktreeId> = project
                .read(cx)
                .worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .collect();
            for worktree_id in worktree_ids {
                suggest_for_worktree(worktree_id, &project, window, cx);
            }
        })
    })
    .detach_and_log_err(cx);
}

fn suggest_for_worktree(
    worktree_id: WorktreeId,
    project: &gpui::Entity<Project>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(worktree) = project.read(cx).worktree_for_id(worktree_id, cx) else {
        return;
    };

    let worktree = worktree.read(cx);

    if !dev_container::supports_dev_containers(project.read(cx), cx) {
        return;
    }

    if find_configs_in_snapshot(worktree).is_empty() {
        return;
    }

    let message = format!(
        "{} contains a Dev Container configuration file. Would you like to re-open it in a container?",
        worktree.root_name_str()
    );
    show_suggestion(worktree_id, message.into(), project, window, cx);
}

/// Suggests opening the project in the dev container of a configuration kept
/// for its repository outside of it, once the remotes of the repository are
/// known. `checked_remote_urls` holds the remotes that were already looked
/// up, as the repository is updated often.
pub fn suggest_for_repository_configuration(
    workspace: &mut Workspace,
    checked_remote_urls: &mut Vec<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project_entity = workspace.project().clone();
    let project = project_entity.read(cx);
    if !project.is_local() || !dev_container::supports_dev_containers(project, cx) {
        return;
    }
    let Some(worktree_id) = project
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).id())
    else {
        return;
    };
    let configuration_paths = dev_container::repository_configuration_paths(cx);
    let remote_urls = repository_remote_urls(project, cx);
    // The repository is updated often, so its remotes are compared first.
    if configuration_paths.is_empty()
        || remote_urls.is_empty()
        || remote_urls == *checked_remote_urls
    {
        return;
    }
    let has_own_configuration = project
        .worktrees(cx)
        .any(|worktree| !find_configs_in_snapshot(worktree.read(cx)).is_empty());
    if has_own_configuration {
        return;
    }
    *checked_remote_urls = remote_urls.clone();
    let fs = project.fs().clone();
    cx.spawn_in(window, async move |workspace, cx| {
        let configs = cx
            .background_spawn(async move {
                find_repository_configurations(fs.as_ref(), &configuration_paths, &remote_urls)
                    .await
            })
            .await;
        if configs.is_empty() {
            return;
        }
        workspace
            .update_in(cx, |_, window, cx| {
                let Some(worktree) = project_entity.read(cx).worktree_for_id(worktree_id, cx)
                else {
                    return;
                };
                let message = format!(
                    "A Dev Container configuration is kept for the repository of {}. Would you like to re-open it in a container?",
                    worktree.read(cx).root_name_str()
                );
                show_suggestion(worktree_id, message.into(), &project_entity, window, cx);
            })
            .log_err();
    })
    .detach();
}

fn show_suggestion(
    worktree_id: WorktreeId,
    message: SharedString,
    project: &gpui::Entity<Project>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(worktree) = project.read(cx).worktree_for_id(worktree_id, cx) else {
        return;
    };
    let worktree = worktree.read(cx);

    let abs_path = worktree.abs_path();
    let project_path = abs_path.to_string_lossy().to_string();
    let dismiss_path = dismiss_path_for_worktree(project, abs_path.as_ref(), cx);
    let key_for_dismiss = project_devcontainer_key(&dismiss_path);

    let already_dismissed = KeyValueStore::global(cx)
        .read_kvp(&key_for_dismiss)
        .ok()
        .flatten()
        .is_some();

    if already_dismissed {
        return;
    }

    cx.on_next_frame(window, move |workspace, _window, cx| {
        // The project is already being opened in a dev container, as when
        // a rebuild reopened it here first.
        if workspace.active_modal::<RemoteServerProjects>(cx).is_some() {
            return;
        }

        let notification_id = suggestion_notification_id(&project_path);

        workspace.show_notification(notification_id, cx, |cx| {
            cx.new(move |cx| {
                let message = message.clone();
                let tooltip_text: SharedString = project_path.clone().into();
                MessageNotification::new_from_builder(cx, move |_window, _cx| {
                    div()
                        .id("dev-container-suggest-message")
                        .child(Label::new(message.clone()))
                        .tooltip(Tooltip::text(tooltip_text.clone()))
                        .into_any_element()
                })
                .primary_message("Yes, Open in Container")
                .primary_icon(IconName::Check)
                .primary_icon_color(Color::Success)
                .primary_on_click({
                    move |window, cx| {
                        window.dispatch_action(Box::new(zed_actions::OpenDevContainer), cx);
                    }
                })
                .secondary_message("Don't Show Again")
                .secondary_icon(IconName::Close)
                .secondary_icon_color(Color::Error)
                .secondary_on_click({
                    move |_window, cx| {
                        let key = key_for_dismiss.clone();
                        let kvp = KeyValueStore::global(cx);
                        cx.background_spawn(async move {
                            kvp.write_kvp(key, "dismissed".to_string()).await.log_err();
                        })
                        .detach();
                    }
                })
            })
        });
    });
}

struct DevContainerSuggestionNotification;

fn suggestion_notification_id(project_path: &str) -> NotificationId {
    NotificationId::composite::<DevContainerSuggestionNotification>(SharedString::from(
        project_path.to_string(),
    ))
}

/// Dismisses the suggestions to open the project in a dev container, once
/// it is being opened in one.
pub(crate) fn dismiss_suggestions(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let project_paths = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    for project_path in project_paths {
        workspace.dismiss_notification(&suggestion_notification_id(&project_path), cx);
    }
}

pub fn open_dev_container_from_cli(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.set_open_in_dev_container(false);
    let task = cx.spawn_in(window, async move |workspace, cx| {
        let scans_complete =
            workspace.update(cx, |workspace, cx| workspace.worktree_scans_complete(cx))?;
        scans_complete.await;

        workspace.update_in(cx, |workspace, window, cx| {
            let has_configs = workspace
                .project()
                .read(cx)
                .worktrees(cx)
                .any(|worktree| !find_configs_in_snapshot(worktree.read(cx)).is_empty());
            if has_configs {
                cx.on_next_frame(window, move |_workspace, window, cx| {
                    window.dispatch_action(Box::new(zed_actions::OpenDevContainer), cx);
                });
            } else {
                log::warn!("--dev-container: no devcontainer configuration found in project");
            }
        })
    });
    workspace.set_dev_container_task(task);
}
