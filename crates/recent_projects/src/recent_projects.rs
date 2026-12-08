mod attach_to_container;
mod clone_in_volume;
mod dev_container_list;
mod dev_container_suggest;
pub mod disconnected_overlay;
mod remote_connections;
mod remote_servers;
pub mod sidebar_recent_projects;
mod ssh_config;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
};

use fs::Fs;

#[cfg(target_os = "windows")]
mod wsl_picker;

use remote::{DevContainerOrigin, RemoteConnectionOptions};
pub use remote_connection::{RemoteConnectionModal, connect, connect_with_modal};
pub use remote_connections::{navigate_to_positions, open_remote_project};

use disconnected_overlay::DisconnectedOverlay;
use fuzzy_nucleo::{
    MaxResults, StringMatch, StringMatchCandidate, StringMatchOptions, match_strings,
};
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Subscription, Task, TaskExt, WeakEntity, Window, WindowHandle, actions, px,
};

use picker::{
    Picker, PickerDelegate, ScrollBehavior,
    highlighted_match_with_paths::{HighlightedMatch, HighlightedMatchWithPaths},
};
use project::{Worktree, git_store::Repository};
pub use remote_connections::RemoteSettings;
pub use remote_servers::RemoteServerProjects;
use settings::{DefaultOpenBehavior, Settings, WorktreeId};
use workspace::{OpenPathPromptMode, ProjectGroupKey};

use dev_container::{DevContainerBuildMode, DevContainerConfig, DevContainerContext};
use ui::{
    ButtonLike, ContextMenu, Divider, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing,
    ListSubHeader, PopoverMenu, PopoverMenuHandle, TintColor, Tooltip, prelude::*,
};
use util::{
    ResultExt,
    paths::{PathExt, PathStyle},
};
use workspace::{
    HistoryManager, Item as _, ModalView, MultiWorkspace, OpenMode, OpenOptions, OpenVisible,
    RecentWorkspace, RemovalIntent, SerializedWorkspaceLocation, Workspace, WorkspaceDb,
    WorkspaceId,
    notifications::{
        DetachAndPromptErr, NotificationId, simple_message_notification::MessageNotification,
    },
    security_modal::SecurityModal,
    with_active_or_new_workspace,
};
use zed_actions::{
    AttachToRunningContainer, CloneRepositoryInContainerVolume,
    CloneRepositoryInNamedContainerVolume, ConfigureDevContainerFeatures,
    ExploreVolumeInDevContainer, OpenAttachedContainerConfiguration, OpenDevContainer,
    OpenDevContainerConfiguration, OpenFolderInDevContainer, OpenRecent, OpenRemote,
    RebuildDevContainer, RebuildDevContainerWithoutCache, ReopenFolderLocally, ShowDevContainerLog,
    ShowDevContainers, SwitchDevContainer,
};

actions!(
    recent_projects,
    [ToggleActionsMenu, RemoveSelected, AddToWorkspace,]
);

#[derive(Clone, Debug)]
struct OpenFolderEntry {
    worktree_id: WorktreeId,
    name: SharedString,
    path: PathBuf,
    branch: Option<SharedString>,
    is_active: bool,
    connection_options: Option<RemoteConnectionOptions>,
}

#[derive(Clone, Debug)]
enum ProjectPickerEntry {
    Header(SharedString),
    /// A currently open folder from the active workspace's "Current Folders" section.
    ///
    /// `index` points into `RecentProjectsDelegate::open_folders`, and `positions` stores the
    /// fuzzy-match highlight positions for rendering the folder name.
    OpenFolder {
        index: usize,
        positions: Vec<usize>,
    },
    /// A project group from the current window's "This Window" section.
    ///
    /// These entries come from `RecentProjectsDelegate::window_project_groups`, not from the
    /// recent-project database. Empty queries list every project group known to the current
    /// window; non-empty queries list matching project groups. Confirming one activates or loads
    /// that project group in the current window, while secondary confirm can move local project
    /// groups to a new window when multiple groups are available.
    ProjectGroup(StringMatch),
    /// A workspace from the recent-project database's "Recent Projects" section.
    ///
    /// The match's `candidate_id` indexes into `RecentProjectsDelegate::workspaces`. Confirming
    /// one opens that recent workspace in either the current window or a new window, depending on
    /// whether the picker was invoked for new-window behavior and whether this was a primary or
    /// secondary confirm.
    RecentProject(StringMatch),
}

fn is_selectable_entry(entry: &ProjectPickerEntry) -> bool {
    matches!(
        entry,
        ProjectPickerEntry::OpenFolder { .. }
            | ProjectPickerEntry::ProjectGroup(_)
            | ProjectPickerEntry::RecentProject(_)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectPickerStyle {
    Modal,
    Popover,
}

fn get_open_folders(workspace: &Workspace, cx: &App) -> Vec<OpenFolderEntry> {
    let project = workspace.project().read(cx);
    let connection_options = project.remote_connection_options(cx);
    let visible_worktrees: Vec<_> = project.visible_worktrees(cx).collect();

    if visible_worktrees.len() <= 1 {
        return Vec::new();
    }

    let active_worktree_id = if let Some(repo) = project.active_repository(cx) {
        let repo = repo.read(cx);
        let repo_path = &repo.work_directory_abs_path;
        project.visible_worktrees(cx).find_map(|worktree| {
            let worktree_path = worktree.read(cx).abs_path();
            (worktree_path == *repo_path || worktree_path.starts_with(repo_path.as_ref()))
                .then(|| worktree.read(cx).id())
        })
    } else {
        project
            .visible_worktrees(cx)
            .next()
            .map(|wt| wt.read(cx).id())
    };

    let mut all_paths: Vec<PathBuf> = visible_worktrees
        .iter()
        .map(|wt| wt.read(cx).abs_path().to_path_buf())
        .collect();
    all_paths.sort_unstable();
    all_paths.dedup();
    let path_details =
        util::disambiguate::compute_disambiguation_details(&all_paths, |path, detail| {
            project::path_suffix(path, detail)
        });
    let path_detail_map: std::collections::HashMap<PathBuf, usize> =
        all_paths.into_iter().zip(path_details).collect();

    let git_store = project.git_store().read(cx);
    let repositories: Vec<_> = git_store.repositories().values().cloned().collect();

    let mut entries: Vec<OpenFolderEntry> = visible_worktrees
        .into_iter()
        .map(|worktree| {
            let worktree_ref = worktree.read(cx);
            let worktree_id = worktree_ref.id();
            let path = worktree_ref.abs_path().to_path_buf();
            let detail = path_detail_map.get(&path).copied().unwrap_or(0);
            let name = SharedString::from(project::path_suffix(&path, detail));
            let branch = get_branch_for_worktree(worktree_ref, &repositories, cx);
            let is_active = active_worktree_id == Some(worktree_id);
            OpenFolderEntry {
                worktree_id,
                name,
                path,
                branch,
                is_active,
                connection_options: connection_options.cloned(),
            }
        })
        .collect();

    entries.sort_by_key(|entry| entry.name.to_lowercase());
    entries
}

fn get_branch_for_worktree(
    worktree: &Worktree,
    repositories: &[Entity<Repository>],
    cx: &App,
) -> Option<SharedString> {
    let worktree_abs_path = worktree.abs_path();
    repositories
        .iter()
        .filter(|repo| {
            let repo_path = &repo.read(cx).work_directory_abs_path;
            *repo_path == worktree_abs_path || worktree_abs_path.starts_with(repo_path.as_ref())
        })
        .max_by_key(|repo| repo.read(cx).work_directory_abs_path.as_os_str().len())
        .and_then(|repo| {
            repo.read(cx)
                .branch
                .as_ref()
                .map(|branch| SharedString::from(branch.name().to_string()))
        })
}

pub(crate) fn default_open_in_new_window(cx: &App) -> bool {
    matches!(
        workspace::WorkspaceSettings::get_global(cx).default_open_behavior,
        DefaultOpenBehavior::NewWindow
    )
}

/// Registers the actions of a window whose project is in a container.
fn register_container_actions(
    workspace: &mut Workspace,
    _: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    let is_in_container = matches!(
        workspace.project().read(cx).remote_connection_options(cx),
        Some(RemoteConnectionOptions::Docker(_))
    );
    if !is_in_container {
        return;
    }
    suggest_rebuild_when_configuration_changes(workspace, cx);
    workspace.register_action(|workspace, _: &ReopenFolderLocally, window, cx| {
        let container_workspace = cx.entity();
        let reopen = reopen_folder_locally(workspace, window, cx);
        cx.spawn_in(window, async move |_, cx| {
            let (window, _) = reopen.await?;
            // Leaving the container closes its project in the window, which
            // stops the container as its shutdown action asks.
            window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.remove(
                        [container_workspace],
                        RemovalIntent::CloseProject,
                        window,
                        cx,
                    )
                })?
                .await?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to reopen the folder",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    });
    workspace.register_action(|workspace, _: &RebuildDevContainer, window, cx| {
        rebuild_from_container(DevContainerBuildMode::Rebuild, workspace, window, cx);
    });
    workspace.register_action(|workspace, _: &SwitchDevContainer, window, cx| {
        switch_dev_container(workspace, window, cx);
    });
    workspace.register_action(
        |workspace, _: &RebuildDevContainerWithoutCache, window, cx| {
            rebuild_from_container(
                DevContainerBuildMode::RebuildWithoutCache,
                workspace,
                window,
                cx,
            );
        },
    );
}

/// Offers to rebuild the dev container of a window when the configuration it
/// was created from changes, as the container only follows it once rebuilt.
fn suggest_rebuild_when_configuration_changes(
    workspace: &mut Workspace,
    cx: &mut Context<Workspace>,
) {
    struct ConfigurationChanged;

    let project = workspace.project().clone();
    let origin = project
        .read(cx)
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.dev_container_origin());
    let Some(config_path) = origin.and_then(|origin| {
        Some(format!(
            "{}/{}",
            origin.workspace_folder.as_ref()?.trim_end_matches('/'),
            origin.relative_config_file()?
        ))
    }) else {
        return;
    };
    // A project in a container does not tell changes from additions, so
    // the file is taken to have changed when its modification time has.
    let config_modified_at = move |project: &Entity<project::Project>, cx: &App| {
        project.read(cx).worktrees(cx).find_map(|worktree| {
            let worktree = worktree.read(cx);
            let worktree_root = worktree.abs_path().to_string_lossy().into_owned();
            let relative_path = config_path
                .strip_prefix(worktree_root.trim_end_matches('/'))?
                .strip_prefix('/')?;
            let relative_path = util::rel_path::RelPath::from_unix_str(relative_path).ok()?;
            worktree.entry_for_path(relative_path)?.mtime
        })
    };
    let mut last_modified_at = config_modified_at(&project, cx);
    cx.subscribe(&project, move |workspace, project, event, cx| {
        if !matches!(event, project::Event::WorktreeUpdatedEntries(..)) {
            return;
        }
        let Some(modified_at) = config_modified_at(&project, cx) else {
            return;
        };
        let configuration_changed =
            last_modified_at.is_some_and(|last_modified_at| last_modified_at != modified_at);
        last_modified_at = Some(modified_at);
        if !configuration_changed {
            return;
        }
        workspace.show_notification(NotificationId::unique::<ConfigurationChanged>(), cx, |cx| {
            cx.new(|cx| {
                MessageNotification::new(
                    "The dev container configuration changed. Rebuild the container to apply it.",
                    cx,
                )
                .primary_message("Rebuild")
                .primary_on_click(|window, cx| {
                    window.dispatch_action(RebuildDevContainer.boxed_clone(), cx);
                })
            })
        });
    })
    .detach();
}

/// Reopens the project a dev container was created from outside of the
/// container, in the same window.
fn reopen_folder_locally(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<anyhow::Result<(WindowHandle<MultiWorkspace>, DevContainerOrigin)>> {
    let project = workspace.project().read(cx);
    let container = match project.remote_connection_options(cx) {
        Some(RemoteConnectionOptions::Docker(container)) => Some(container.clone()),
        _ => None,
    };
    let origin = project
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.dev_container_origin());
    let app_state = workspace.app_state().clone();
    let open_options = OpenOptions {
        requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
        ..OpenOptions::default()
    };
    cx.spawn_in(window, async move |_, cx| {
        let (container, origin) = anyhow::Context::context(
            container.zip(origin),
            "This container was not created from a project, so there is no folder to reopen.",
        )?;
        let paths = vec![PathBuf::from(&origin.local_folder)];
        let window = match container.host {
            Some(host) => {
                open_remote_project(
                    host.connection_options(),
                    paths,
                    app_state,
                    open_options,
                    cx,
                )
                .await?
            }
            None => {
                cx.update(|_, cx| workspace::open_paths(&paths, app_state, open_options, cx))?
                    .await?
                    .window
            }
        };
        Ok((window, origin))
    })
}

/// The configuration of a dev container from the path of its
/// `devcontainer.json`, relative to the project or absolute.
pub(crate) fn dev_container_config_of_file(config_path: PathBuf) -> DevContainerConfig {
    let named_folder = config_path
        .parent()
        .filter(|folder| {
            folder.parent().and_then(|parent| parent.file_name())
                == Some(OsStr::new(".devcontainer"))
        })
        .and_then(|folder| folder.file_name());
    match named_folder {
        Some(name) => DevContainerConfig {
            name: name.to_string_lossy().into_owned(),
            config_path,
        },
        None if config_path.file_name() == Some(OsStr::new(".devcontainer.json")) => {
            DevContainerConfig {
                config_path,
                ..DevContainerConfig::root_config()
            }
        }
        None => DevContainerConfig {
            config_path,
            ..DevContainerConfig::default_config()
        },
    }
}

/// Leaves the container for the project it was created from, and replaces
/// the container from there.
fn rebuild_from_container(
    build_mode: DevContainerBuildMode,
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let reopen = reopen_folder_locally(workspace, window, cx);
    cx.spawn_in(window, async move |_, cx| {
        let (window, origin) = reopen.await?;
        let config = origin
            .relative_config_file()
            .map(PathBuf::from)
            // A configuration kept outside of the project, for its repository.
            .or_else(|| origin.config_file.as_ref().map(PathBuf::from))
            .map(|config_file| vec![dev_container_config_of_file(config_file)]);
        window.update(cx, |multi_workspace, window, cx| {
            multi_workspace
                .workspace()
                .clone()
                .update(cx, |workspace, cx| {
                    show_dev_container_modal(workspace, build_mode, config, window, cx);
                });
        })
    })
    .detach_and_prompt_err(
        "Failed to rebuild the dev container",
        window,
        cx,
        |error, _, _| Some(format!("{error:#}")),
    );
}

/// Leaves the container for the project it was created from, and opens the
/// project in the container of another of its configurations.
fn switch_dev_container(workspace: &Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project();
    let current_config_file = project
        .read(cx)
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.dev_container_origin())
        .and_then(|origin| origin.relative_config_file());
    // The project is mounted in its container, configurations included, and
    // may not be scanned yet once it is reopened outside of it.
    let configs = remote_servers::dev_container_configs(project, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let other_configs = configs
            .await
            .into_iter()
            .filter(|config| {
                let config_file = config.config_path.to_string_lossy().replace('\\', "/");
                Some(config_file) != current_config_file
            })
            .collect::<Vec<_>>();
        if other_configs.is_empty() {
            cx.prompt(
                gpui::PromptLevel::Info,
                "This project has no other dev container configuration",
                None,
                &["OK"],
            )
            .await
            .ok();
            return Ok(());
        }
        let container_workspace =
            anyhow::Context::context(workspace.upgrade(), "the window was closed")?;
        let reopen = container_workspace.update_in(cx, |workspace, window, cx| {
            reopen_folder_locally(workspace, window, cx)
        })?;
        let (window, _) = reopen.await?;
        // Leaving the container closes its project in the window, which
        // stops the container as its shutdown action asks.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.remove(
                    [container_workspace],
                    RemovalIntent::CloseProject,
                    window,
                    cx,
                )
            })?
            .await?;
        window.update(cx, |multi_workspace, window, cx| {
            multi_workspace
                .workspace()
                .clone()
                .update(cx, |workspace, cx| {
                    show_dev_container_modal(
                        workspace,
                        DevContainerBuildMode::Reuse,
                        Some(other_configs),
                        window,
                        cx,
                    );
                });
        })
    })
    .detach_and_prompt_err(
        "Failed to switch the dev container",
        window,
        cx,
        |error, _, _| Some(format!("{error:#}")),
    );
}

/// The `devcontainer.json` of the project of a workspace, and whether it is on
/// this machine while the project is in a container.
fn dev_container_configuration_file(
    workspace: &Workspace,
    cx: &mut Context<Workspace>,
) -> Task<Option<(PathBuf, bool)>> {
    let project = workspace.project().read(cx);
    let container_is_on_this_machine = matches!(
        project.remote_connection_options(cx),
        Some(RemoteConnectionOptions::Docker(container)) if container.host.is_none()
    );
    let origin = project
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.dev_container_origin());
    match origin {
        Some(origin) => {
            // The project is mounted in its container, configuration included.
            let file_in_container = origin
                .workspace_folder
                .as_ref()
                .zip(origin.relative_config_file())
                .map(|(workspace_folder, config_file)| {
                    PathBuf::from(format!(
                        "{}/{config_file}",
                        workspace_folder.trim_end_matches('/')
                    ))
                });
            Task::ready(match file_in_container {
                Some(file_in_container) => Some((file_in_container, false)),
                // A configuration kept outside of the project, for its
                // repository, is not in the container.
                None if container_is_on_this_machine => origin
                    .config_file
                    .map(|config_file| (PathBuf::from(config_file), true)),
                None => None,
            })
        }
        None => {
            let directory = project.active_project_directory(cx);
            let configs = remote_servers::dev_container_configs(workspace.project(), cx);
            cx.background_spawn(async move {
                let config = configs.await.into_iter().next()?;
                Some((directory?.join(config.config_path), false))
            })
        }
    }
}

fn open_dev_container_configuration(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let config_file = dev_container_configuration_file(workspace, cx);
        let app_state = workspace.app_state().clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let Some((config_file, opens_on_this_machine)) = config_file.await else {
                return offer_to_create_dev_container_configuration(cx).await;
            };
            if opens_on_this_machine {
                let open_options = OpenOptions {
                    open_mode: OpenMode::NewWindow,
                    ..OpenOptions::default()
                };
                cx.update(|_, cx| {
                    workspace::open_paths(&[config_file], app_state, open_options, cx)
                })?
                .await?;
            } else {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_abs_path(
                            config_file,
                            OpenOptions {
                                visible: Some(OpenVisible::None),
                                ..OpenOptions::default()
                            },
                            window,
                            cx,
                        )
                    })?
                    .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to open the dev container configuration",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    });
}

fn configure_dev_container_features(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let config_file = dev_container_configuration_file(workspace, cx);
        let fs = workspace.app_state().fs.clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let Some((config_file, is_outside_of_the_project)) = config_file.await else {
                return offer_to_create_dev_container_configuration(cx).await;
            };
            if is_outside_of_the_project {
                let configuration = fs.load(&config_file).await?;
                workspace.update_in(cx, |workspace, window, cx| {
                    dev_container_ui::configure_features_of_configuration(
                        workspace,
                        configuration,
                        move |configuration, window, cx| {
                            let fs = fs.clone();
                            let config_file = config_file.clone();
                            window
                                .spawn(cx, async move |_| {
                                    fs.atomic_write(config_file, configuration).await
                                })
                                .detach_and_prompt_err(
                                    "Failed to write the dev container configuration",
                                    window,
                                    cx,
                                    |error, _, _| Some(format!("{error:#}")),
                                );
                        },
                        window,
                        cx,
                    );
                })?;
                return anyhow::Ok(());
            }

            let editor = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(
                        config_file,
                        OpenOptions {
                            visible: Some(OpenVisible::None),
                            ..OpenOptions::default()
                        },
                        window,
                        cx,
                    )
                })?
                .await?
                .downcast::<editor::Editor>()
                .ok_or_else(|| {
                    anyhow::anyhow!("the dev container configuration did not open in an editor")
                })?;
            workspace.update_in(cx, |workspace, window, cx| {
                let configuration = editor.read(cx).text(cx);
                let project = workspace.project().clone();
                dev_container_ui::configure_features_of_configuration(
                    workspace,
                    configuration,
                    move |configuration, window, cx| {
                        let save = editor.update(cx, |editor, cx| {
                            editor.set_text(configuration, window, cx);
                            editor.save(
                                workspace::item::SaveOptions::default(),
                                project.clone(),
                                window,
                                cx,
                            )
                        });
                        save.detach_and_prompt_err(
                            "Failed to save the dev container configuration",
                            window,
                            cx,
                            |error, _, _| Some(format!("{error:#}")),
                        );
                    },
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to configure the dev container Features",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    });
}

async fn offer_to_create_dev_container_configuration(
    cx: &mut gpui::AsyncWindowContext,
) -> anyhow::Result<()> {
    let answer = cx.update(|window, cx| {
        window.prompt(
            gpui::PromptLevel::Info,
            "This project has no dev container configuration",
            None,
            &["Create One", "Cancel"],
            cx,
        )
    })?;
    if answer.await == Ok(0) {
        cx.update(|window, cx| {
            let create = cx.build_action("projects::InitializeDevContainer", None)?;
            window.dispatch_action(create, cx);
            anyhow::Ok(())
        })??;
    }
    Ok(())
}

fn open_dev_container_modal(build_mode: DevContainerBuildMode, cx: &mut App) {
    with_active_or_new_workspace(cx, move |workspace, window, cx| {
        show_dev_container_modal(workspace, build_mode, None, window, cx);
    });
}

/// Opens the project in a dev container, and lets the user choose among
/// `configs`, or the configurations of the project without them, when there
/// are several.
pub(crate) fn show_dev_container_modal(
    workspace: &mut Workspace,
    build_mode: DevContainerBuildMode,
    configs: Option<Vec<DevContainerConfig>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !dev_container::supports_dev_containers(workspace.project().read(cx), cx) {
        cx.spawn_in(window, async move |_, cx| {
            cx.prompt(
                gpui::PromptLevel::Critical,
                "Dev containers aren't available for this project",
                Some("Open a local folder, or a folder on an SSH host or in a WSL distribution."),
                &["OK"],
            )
            .await
            .ok();
        })
        .detach();
        return;
    }

    if let Some(distro) = dev_container::wsl_distro_of_engine(workspace.project().read(cx), cx) {
        open_dev_container_in_wsl(workspace, distro, build_mode, window, cx);
        return;
    }

    if !remote_servers::project_is_trusted(workspace.project(), cx) {
        ask_to_trust_before_opening_dev_container(workspace, build_mode, configs, window, cx);
        return;
    }

    dev_container_suggest::dismiss_suggestions(workspace, cx);
    // Known configurations do not have to be found in the project, which
    // may not be scanned yet when it was just opened.
    let configs = match configs {
        Some(configs) => Task::ready(configs),
        None => remote_servers::dev_container_configs(workspace.project(), cx),
    };
    // Without a folder, the modal says that one has to be opened.
    let has_project_directory = workspace
        .project()
        .read(cx)
        .active_project_directory(cx)
        .is_some();
    cx.spawn_in(window, async move |workspace, cx| {
        let configs = configs.await;
        if configs.is_empty() && has_project_directory {
            offer_to_create_dev_container_configuration(cx)
                .await
                .log_err();
            return;
        }
        workspace
            .update_in(cx, |workspace, window, cx| {
                toggle_dev_container_modal(workspace, build_mode, configs, window, cx)
            })
            .log_err();
    })
    .detach();
}

/// Reopens the project in a WSL distribution, whose container engine then
/// creates its dev container.
fn open_dev_container_in_wsl(
    workspace: &mut Workspace,
    distro_name: String,
    build_mode: DevContainerBuildMode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(project_directory) = workspace.project().read(cx).active_project_directory(cx) else {
        return;
    };
    let app_state = workspace.app_state().clone();
    let open_options = OpenOptions {
        requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
        ..OpenOptions::default()
    };
    let options = remote::WslConnectionOptions {
        distro_name,
        user: None,
    };
    cx.spawn_in(window, async move |_, cx| {
        let directory = options
            .abs_windows_path_to_wsl_path(&project_directory)
            .await?;
        let opened = open_remote_project(
            RemoteConnectionOptions::Wsl(options),
            vec![PathBuf::from(directory)],
            app_state,
            open_options,
            cx,
        )
        .await?;
        opened.update(cx, |_, window, cx| {
            let action = match build_mode {
                DevContainerBuildMode::Reuse => OpenDevContainer.boxed_clone(),
                DevContainerBuildMode::Rebuild => RebuildDevContainer.boxed_clone(),
                DevContainerBuildMode::RebuildWithoutCache => {
                    RebuildDevContainerWithoutCache.boxed_clone()
                }
            };
            window.dispatch_action(action, cx);
        })?;
        anyhow::Ok(())
    })
    .detach_and_prompt_err(
        "Failed to open the project in WSL",
        window,
        cx,
        |_, _, _| None,
    );
}

fn toggle_dev_container_modal(
    workspace: &mut Workspace,
    build_mode: DevContainerBuildMode,
    configs: Vec<DevContainerConfig>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let fs = workspace.project().read(cx).fs().clone();
    let app_state = workspace.app_state().clone();
    let dev_container_context = DevContainerContext::from_project(workspace.project().read(cx), cx)
        .map(|mut context| {
            context.build_mode = build_mode;
            context
        });
    let handle = cx.entity().downgrade();
    workspace.toggle_modal(window, cx, |window, cx| {
        RemoteServerProjects::new_dev_container(
            fs,
            configs,
            app_state,
            dev_container_context,
            window,
            handle,
            cx,
        )
    });
}

/// Shows the security modal of the project, and opens it in a dev container
/// once the user trusts it there.
fn ask_to_trust_before_opening_dev_container(
    workspace: &mut Workspace,
    build_mode: DevContainerBuildMode,
    configs: Option<Vec<DevContainerConfig>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace.active_modal::<SecurityModal>(cx).is_none() {
        workspace.show_worktree_trust_security_modal(true, window, cx);
    }
    let Some(security_modal) = workspace.active_modal::<SecurityModal>(cx) else {
        return;
    };
    let project = workspace.project().clone();
    // The modal can be released before its dismiss event is delivered, when
    // trusting the project closes it, so its release is what is waited for.
    cx.observe_release_in(&security_modal, window, move |_, _, window, cx| {
        if remote_servers::project_is_trusted(&project, cx) {
            let configs = configs.clone();
            cx.defer_in(window, move |workspace, window, cx| {
                show_dev_container_modal(workspace, build_mode, configs, window, cx);
            });
        }
    })
    .detach();
}

pub fn init(cx: &mut App) {
    #[cfg(target_os = "windows")]
    cx.on_action(|open_wsl: &zed_actions::wsl_actions::OpenFolderInWsl, cx| {
        let create_new_window = open_wsl
            .create_new_window
            .unwrap_or_else(|| default_open_in_new_window(cx));
        with_active_or_new_workspace(cx, move |workspace, window, cx| {
            use gpui::PathPromptOptions;
            use project::DirectoryLister;

            let paths = workspace.prompt_for_open_path(
                PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: false,
                    prompt: None,
                },
                DirectoryLister::Local(
                    workspace.project().clone(),
                    workspace.app_state().fs.clone(),
                ),
                OpenPathPromptMode::SelectPath,
                window,
                cx,
            );

            let app_state = workspace.app_state().clone();
            let window_handle = window.window_handle().downcast::<MultiWorkspace>();

            cx.spawn_in(window, async move |workspace, cx| {
                use util::paths::SanitizedPath;

                let Some(result) = paths.await.log_err().flatten() else {
                    return;
                };
                let paths = result.paths;

                let wsl_path = paths
                    .iter()
                    .find_map(util::paths::WslPath::from_path);

                if let Some(util::paths::WslPath { distro, path }) = wsl_path {
                    use remote::WslConnectionOptions;

                    let connection_options = RemoteConnectionOptions::Wsl(WslConnectionOptions {
                        distro_name: distro.to_string(),
                        user: None,
                    });

                    let requesting_window = match create_new_window {
                        false => window_handle,
                        true => None,
                    };

                    let open_options = workspace::OpenOptions {
                        requesting_window,
                        ..Default::default()
                    };

                    open_remote_project(connection_options, vec![path.into()], app_state, open_options, cx).await.log_err();
                    return;
                }

                let paths = paths
                    .into_iter()
                    .filter_map(|path| SanitizedPath::new(&path).local_to_wsl())
                    .collect::<Vec<_>>();

                if paths.is_empty() {
                    let message = indoc::indoc! { r#"
                        Invalid path specified when trying to open a folder inside WSL.

                        Please note that Zed currently does not support opening network share folders inside wsl.
                    "#};

                    let _ = cx.prompt(gpui::PromptLevel::Critical, "Invalid path", Some(&message), &["OK"]).await;
                    return;
                }

                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        crate::wsl_picker::WslOpenModal::new(paths, create_new_window, window, cx)
                    });
                }).log_err();
            })
            .detach();
        });
    });

    #[cfg(target_os = "windows")]
    cx.on_action(|open_wsl: &zed_actions::wsl_actions::OpenWsl, cx| {
        let create_new_window = open_wsl
            .create_new_window
            .unwrap_or_else(|| default_open_in_new_window(cx));
        with_active_or_new_workspace(cx, move |workspace, window, cx| {
            let handle = cx.entity().downgrade();
            let fs = workspace.project().read(cx).fs().clone();
            workspace.toggle_modal(window, cx, |window, cx| {
                RemoteServerProjects::wsl(create_new_window, fs, window, handle, cx)
            });
        });
    });

    #[cfg(target_os = "windows")]
    cx.on_action(|open_wsl: &remote::OpenWslPath, cx| {
        let open_wsl = open_wsl.clone();
        with_active_or_new_workspace(cx, move |workspace, window, cx| {
            let fs = workspace.project().read(cx).fs().clone();
            add_wsl_distro(fs, &open_wsl.distro, cx);
            let requesting_window =
                match workspace::WorkspaceSettings::get_global(cx).default_open_behavior {
                    DefaultOpenBehavior::ExistingWindow => {
                        window.window_handle().downcast::<MultiWorkspace>()
                    }
                    DefaultOpenBehavior::NewWindow => None,
                };
            let open_options = OpenOptions {
                requesting_window,
                ..Default::default()
            };

            let app_state = workspace.app_state().clone();

            cx.spawn_in(window, async move |_, cx| {
                open_remote_project(
                    RemoteConnectionOptions::Wsl(open_wsl.distro.clone()),
                    open_wsl.paths,
                    app_state,
                    open_options,
                    cx,
                )
                .await
            })
            .detach();
        });
    });

    cx.on_action(|open_recent: &OpenRecent, cx| {
        let create_new_window = open_recent.create_new_window;

        match cx
            .active_window()
            .and_then(|w| w.downcast::<MultiWorkspace>())
        {
            Some(multi_workspace) => {
                cx.defer(move |cx| {
                    multi_workspace
                        .update(cx, |multi_workspace, window, cx| {
                            let window_project_groups: Vec<ProjectGroupKey> =
                                multi_workspace.project_group_keys();

                            let workspace = multi_workspace.workspace().clone();
                            workspace.update(cx, |workspace, cx| {
                                let Some(recent_projects) =
                                    workspace.active_modal::<RecentProjects>(cx)
                                else {
                                    let focus_handle = workspace.focus_handle(cx);
                                    RecentProjects::open(
                                        workspace,
                                        create_new_window,
                                        window_project_groups,
                                        window,
                                        focus_handle,
                                        cx,
                                    );
                                    return;
                                };

                                recent_projects.update(cx, |recent_projects, cx| {
                                    recent_projects
                                        .picker
                                        .update(cx, |picker, cx| picker.cycle_selection(window, cx))
                                });
                            });
                        })
                        .log_err();
                });
            }
            None => {
                with_active_or_new_workspace(cx, move |workspace, window, cx| {
                    let Some(recent_projects) = workspace.active_modal::<RecentProjects>(cx) else {
                        let focus_handle = workspace.focus_handle(cx);
                        RecentProjects::open(
                            workspace,
                            create_new_window,
                            Vec::new(),
                            window,
                            focus_handle,
                            cx,
                        );
                        return;
                    };

                    recent_projects.update(cx, |recent_projects, cx| {
                        recent_projects
                            .picker
                            .update(cx, |picker, cx| picker.cycle_selection(window, cx))
                    });
                });
            }
        }
    });
    cx.on_action(|open_remote: &OpenRemote, cx| {
        let from_existing_connection = open_remote.from_existing_connection;
        let create_new_window = open_remote
            .create_new_window
            .unwrap_or_else(|| default_open_in_new_window(cx));
        with_active_or_new_workspace(cx, move |workspace, window, cx| {
            if from_existing_connection {
                cx.propagate();
                return;
            }
            let handle = cx.entity().downgrade();
            let fs = workspace.project().read(cx).fs().clone();
            workspace.toggle_modal(window, cx, |window, cx| {
                RemoteServerProjects::new(create_new_window, fs, window, handle, cx)
            })
        });
    });

    cx.observe_new(DisconnectedOverlay::register).detach();

    cx.observe_new(register_container_actions).detach();

    cx.on_action(|_: &OpenDevContainerConfiguration, cx| open_dev_container_configuration(cx));
    cx.on_action(|_: &ConfigureDevContainerFeatures, cx| configure_dev_container_features(cx));
    cx.on_action(|_: &OpenDevContainer, cx| {
        open_dev_container_modal(DevContainerBuildMode::Reuse, cx)
    });
    cx.on_action(|_: &AttachToRunningContainer, cx| {
        attach_to_container::open_attach_to_container_modal(
            attach_to_container::Purpose::Attach,
            cx,
        )
    });
    cx.on_action(|_: &CloneRepositoryInContainerVolume, cx| {
        clone_in_volume::open_clone_in_volume_modal(clone_in_volume::TargetVolume::New, cx)
    });
    cx.on_action(|_: &CloneRepositoryInNamedContainerVolume, cx| {
        clone_in_volume::open_clone_in_volume_modal(clone_in_volume::TargetVolume::Named, cx)
    });
    cx.on_action(|_: &ShowDevContainerLog, cx| show_dev_container_log(cx));
    cx.on_action(|_: &ExploreVolumeInDevContainer, cx| {
        clone_in_volume::open_explore_volume_modal(cx)
    });
    cx.on_action(|_: &ShowDevContainers, cx| dev_container_list::open_dev_container_list_modal(cx));
    cx.on_action(|_: &OpenFolderInDevContainer, cx| open_folder_in_dev_container(cx));
    cx.on_action(|_: &OpenAttachedContainerConfiguration, cx| {
        attach_to_container::open_attach_to_container_modal(
            attach_to_container::Purpose::Configure,
            cx,
        )
    });
    cx.on_action(|_: &RebuildDevContainer, cx| {
        open_dev_container_modal(DevContainerBuildMode::Rebuild, cx)
    });
    // Outside of a container, there is no configuration to switch from.
    cx.on_action(|_: &SwitchDevContainer, cx| {
        open_dev_container_modal(DevContainerBuildMode::Reuse, cx)
    });
    cx.on_action(|_: &RebuildDevContainerWithoutCache, cx| {
        open_dev_container_modal(DevContainerBuildMode::RebuildWithoutCache, cx)
    });

    // Subscribe to worktree additions to suggest opening the project in a dev container
    cx.observe_new(
        |workspace: &mut Workspace, window: Option<&mut Window>, cx: &mut Context<Workspace>| {
            let Some(window) = window else {
                return;
            };
            // A workspace has its worktrees scanning before this observer runs, so
            // their update events can't be relied on to trigger the auto-open or the
            // suggestion.
            if workspace.open_in_dev_container() {
                dev_container_suggest::open_dev_container_from_cli(workspace, window, cx);
            } else {
                dev_container_suggest::suggest_after_initial_scans(workspace, window, cx);
            }
            let git_store = workspace.project().read(cx).git_store().clone();
            cx.subscribe_in(&git_store, window, {
                let mut checked_remote_urls = Vec::new();
                move |workspace, _, _: &project::git_store::GitStoreEvent, window, cx| {
                    dev_container_suggest::suggest_for_repository_configuration(
                        workspace,
                        &mut checked_remote_urls,
                        window,
                        cx,
                    );
                }
            })
            .detach();
            cx.subscribe_in(
                workspace.project(),
                window,
                move |workspace, project, event, window, cx| {
                    if let project::Event::WorktreeUpdatedEntries(worktree_id, updated_entries) =
                        event
                    {
                        dev_container_suggest::suggest_on_worktree_updated(
                            workspace,
                            *worktree_id,
                            updated_entries,
                            project,
                            window,
                            cx,
                        );
                    }
                },
            )
            .detach();
        },
    )
    .detach();
}

/// Asks for a folder of this machine, opens it, and opens it in its dev
/// container.
fn open_folder_in_dev_container(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let app_state = workspace.app_state().clone();
        let folder = workspace.prompt_for_open_path(
            gpui::PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("Open in Dev Container".into()),
            },
            project::DirectoryLister::Local(workspace.project().clone(), app_state.fs.clone()),
            OpenPathPromptMode::SelectPath,
            window,
            cx,
        );
        let open_options = OpenOptions {
            requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
            open_mode: if default_open_in_new_window(cx) {
                OpenMode::NewWindow
            } else {
                OpenMode::Activate
            },
            ..OpenOptions::default()
        };
        cx.spawn_in(window, async move |_, cx| {
            let Some(folder) = folder.await?.filter(|folder| !folder.paths.is_empty()) else {
                return anyhow::Ok(());
            };
            let opened = cx
                .update(|_, cx| workspace::open_paths(&folder.paths, app_state, open_options, cx))?
                .await?;
            opened.window.update(cx, |_, window, cx| {
                window.dispatch_action(OpenDevContainer.boxed_clone(), cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to open the folder in a dev container",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    });
}

fn show_dev_container_log(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let path = dev_container::creation_log_path();
        let fs = workspace.app_state().fs.clone();
        cx.spawn_in(window, async move |workspace, cx| {
            if !fs.is_file(&path).await {
                anyhow::bail!("No dev container has been created on this machine yet.");
            }
            let log = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.with_local_workspace(window, cx, move |workspace, window, cx| {
                        workspace.open_abs_path(
                            path,
                            OpenOptions {
                                visible: Some(OpenVisible::None),
                                ..OpenOptions::default()
                            },
                            window,
                            cx,
                        )
                    })
                })?
                .await?
                .await?;
            // What a creation did last, and what made it fail, is at the end.
            if let Some(editor) = log.downcast::<editor::Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to open the dev container log",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    });
}

#[cfg(target_os = "windows")]
pub fn add_wsl_distro(
    fs: Arc<dyn project::Fs>,
    connection_options: &remote::WslConnectionOptions,
    cx: &App,
) {
    use gpui::ReadGlobal;
    use settings::SettingsStore;

    let distro_name = connection_options.distro_name.clone();
    let user = connection_options.user.clone();
    SettingsStore::global(cx).update_settings_file(fs, move |setting, _| {
        let connections = setting
            .remote
            .wsl_connections
            .get_or_insert(Default::default());

        if !connections
            .iter()
            .any(|conn| conn.distro_name == distro_name && conn.user == user)
        {
            use std::collections::BTreeSet;

            connections.push(settings::WslConnection {
                distro_name,
                user,
                projects: BTreeSet::new(),
            })
        }
    });
}

pub struct RecentProjects {
    pub picker: Entity<Picker<RecentProjectsDelegate>>,
    _subscriptions: Vec<Subscription>,
}

impl ModalView for RecentProjects {
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        let submenu_focused = self.picker.update(cx, |picker, cx| {
            picker.delegate.actions_menu_handle.is_focused(window, cx)
        });
        workspace::DismissDecision::Dismiss(!submenu_focused)
    }
}

impl RecentProjects {
    fn new(
        delegate: RecentProjectsDelegate,
        fs: Option<Arc<dyn Fs>>,
        rem_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let style = delegate.style;
        let picker = cx.new(|cx| {
            Picker::list(delegate, window, cx)
                .list_measure_all()
                .initial_width(rems(rem_width))
                .show_scrollbar(true)
        });

        let picker_focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, _| {
            picker.delegate.focus_handle = picker_focus_handle;
        });

        let mut subscriptions = vec![cx.subscribe(&picker, |_, _, _, cx| cx.emit(DismissEvent))];

        if style == ProjectPickerStyle::Popover {
            let picker_focus = picker.focus_handle(cx);
            subscriptions.push(
                cx.on_focus_out(&picker_focus, window, |this, _, window, cx| {
                    let submenu_focused = this.picker.update(cx, |picker, cx| {
                        picker.delegate.actions_menu_handle.is_focused(window, cx)
                    });
                    if !submenu_focused {
                        cx.emit(DismissEvent);
                    }
                }),
            );
        }
        // We do not want to block the UI on a potentially lengthy call to DB, so we're gonna swap
        // out workspace locations once the future runs to completion.
        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(fs) = fs else { return };
            let workspaces = db
                .recent_project_workspaces(fs.as_ref())
                .await
                .log_err()
                .unwrap_or_default();
            this.update_in(cx, move |this, window, cx| {
                this.picker.update(cx, move |picker, cx| {
                    picker.delegate.set_workspaces(workspaces);
                    picker.update_matches(picker.query(cx), window, cx)
                })
            })
            .ok();
        })
        .detach();
        Self {
            picker,
            _subscriptions: subscriptions,
        }
    }

    pub fn open(
        workspace: &mut Workspace,
        create_new_window: Option<bool>,
        window_project_groups: Vec<ProjectGroupKey>,
        window: &mut Window,
        focus_handle: FocusHandle,
        cx: &mut Context<Workspace>,
    ) {
        let weak = cx.entity().downgrade();
        let open_folders = get_open_folders(workspace, cx);
        let fs = Some(workspace.app_state().fs.clone());

        let create_new_window = create_new_window.unwrap_or_else(|| default_open_in_new_window(cx));

        workspace.toggle_modal(window, cx, |window, cx| {
            let delegate = RecentProjectsDelegate::new(
                weak,
                create_new_window,
                focus_handle,
                open_folders,
                window_project_groups,
                ProjectPickerStyle::Modal,
            );

            Self::new(delegate, fs, 42., window, cx)
        })
    }

    pub fn popover(
        workspace: WeakEntity<Workspace>,
        window_project_groups: Vec<ProjectGroupKey>,
        create_new_window: Option<bool>,
        focus_handle: FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let (open_folders, fs) = workspace
            .upgrade()
            .map(|workspace| {
                let workspace = workspace.read(cx);
                (
                    get_open_folders(workspace, cx),
                    Some(workspace.app_state().fs.clone()),
                )
            })
            .unwrap_or_else(|| (Vec::new(), None));

        let create_new_window = create_new_window.unwrap_or_else(|| default_open_in_new_window(cx));

        cx.new(|cx| {
            let delegate = RecentProjectsDelegate::new(
                workspace,
                create_new_window,
                focus_handle,
                open_folders,
                window_project_groups,
                ProjectPickerStyle::Popover,
            );
            let list = Self::new(delegate, fs, 20., window, cx);
            list.picker.focus_handle(cx).focus(window, cx);
            list
        })
    }

    fn handle_toggle_open_menu(
        &mut self,
        _: &ToggleActionsMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            let menu_handle = &picker.delegate.actions_menu_handle;
            if menu_handle.is_deployed() {
                menu_handle.hide(cx);
            } else {
                menu_handle.show(window, cx);
            }
        });
    }

    fn handle_remove_selected(
        &mut self,
        _: &RemoveSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            let ix = picker.delegate.selected_index;

            match picker.delegate.filtered_entries.get(ix) {
                Some(ProjectPickerEntry::OpenFolder { index, .. }) => {
                    if let Some(worktree_id) = picker
                        .delegate
                        .open_folders
                        .get(*index)
                        .map(|f| f.worktree_id)
                    {
                        RecentProjectsDelegate::remove_open_folder(picker, worktree_id, window, cx);
                    }
                }
                Some(ProjectPickerEntry::ProjectGroup(hit)) => {
                    if let Some(key) = picker
                        .delegate
                        .window_project_groups
                        .get(hit.candidate_id)
                        .cloned()
                    {
                        picker.delegate.remove_project_group(key, window, cx);
                        let query = picker.query(cx);
                        picker.update_matches(query, window, cx);
                    }
                }
                Some(ProjectPickerEntry::RecentProject(_)) => {
                    picker.delegate.delete_recent_project(ix, window, cx);
                }
                _ => {}
            }
        });
    }

    fn handle_add_to_workspace(
        &mut self,
        _: &AddToWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            let ix = picker.delegate.selected_index;

            if let Some(ProjectPickerEntry::RecentProject(hit)) =
                picker.delegate.filtered_entries.get(ix)
            {
                if let Some(workspace) = picker.delegate.workspaces.get(hit.candidate_id) {
                    if matches!(workspace.location, SerializedWorkspaceLocation::Local) {
                        let paths_to_add = workspace.paths.paths().to_vec();
                        picker
                            .delegate
                            .add_paths_to_project(paths_to_add, window, cx);
                    }
                }
            }
        });
    }
}

impl EventEmitter<DismissEvent> for RecentProjects {}

impl Focusable for RecentProjects {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for RecentProjects {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("RecentProjects")
            .on_action(cx.listener(Self::handle_toggle_open_menu))
            .on_action(cx.listener(Self::handle_remove_selected))
            .on_action(cx.listener(Self::handle_add_to_workspace))
            .child(self.picker.clone())
    }
}

pub struct RecentProjectsDelegate {
    workspace: WeakEntity<Workspace>,
    open_folders: Vec<OpenFolderEntry>,
    window_project_groups: Vec<ProjectGroupKey>,
    workspaces: Vec<RecentWorkspace>,
    filtered_entries: Vec<ProjectPickerEntry>,
    selected_index: usize,
    render_paths: bool,
    create_new_window: bool,
    snap_selection_to_first_non_header_match: bool,
    focus_handle: FocusHandle,
    style: ProjectPickerStyle,
    actions_menu_handle: PopoverMenuHandle<ContextMenu>,
}

impl RecentProjectsDelegate {
    fn new(
        workspace: WeakEntity<Workspace>,
        create_new_window: bool,
        focus_handle: FocusHandle,
        open_folders: Vec<OpenFolderEntry>,
        window_project_groups: Vec<ProjectGroupKey>,
        style: ProjectPickerStyle,
    ) -> Self {
        let render_paths = style == ProjectPickerStyle::Modal;
        Self {
            workspace,
            open_folders,
            window_project_groups,
            workspaces: Vec::new(),
            filtered_entries: Vec::new(),
            selected_index: 0,
            create_new_window,
            render_paths,
            snap_selection_to_first_non_header_match: true,
            focus_handle,
            style,
            actions_menu_handle: PopoverMenuHandle::default(),
        }
    }

    pub fn set_workspaces(&mut self, workspaces: Vec<RecentWorkspace>) {
        self.workspaces = workspaces;
    }

    fn filtered_entries_include_remote_project(&self) -> bool {
        self.filtered_entries
            .iter()
            .any(|entry| self.entry_is_remote_project(entry))
    }

    fn entry_is_remote_project(&self, entry: &ProjectPickerEntry) -> bool {
        match entry {
            ProjectPickerEntry::Header(_) => false,
            ProjectPickerEntry::OpenFolder { index, .. } => self
                .open_folders
                .get(*index)
                .is_some_and(|folder| folder.connection_options.is_some()),
            ProjectPickerEntry::ProjectGroup(hit) => self
                .window_project_groups
                .get(hit.candidate_id)
                .is_some_and(|key| key.host().is_some()),
            ProjectPickerEntry::RecentProject(hit) => self
                .workspaces
                .get(hit.candidate_id)
                .is_some_and(|workspace| {
                    matches!(workspace.location, SerializedWorkspaceLocation::Remote(_))
                }),
        }
    }
}
impl EventEmitter<DismissEvent> for RecentProjectsDelegate {}
impl PickerDelegate for RecentProjectsDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "recent projects"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search projects…".into()
    }

    fn match_count(&self) -> usize {
        self.filtered_entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        matches!(
            self.filtered_entries.get(ix),
            Some(
                ProjectPickerEntry::OpenFolder { .. }
                    | ProjectPickerEntry::ProjectGroup(_)
                    | ProjectPickerEntry::RecentProject(_)
            )
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> gpui::Task<()> {
        let query = query.trim_start();
        let match_options = StringMatchOptions {
            max_results: MaxResults::limit::<100>(),
            ..Default::default()
        };
        let is_empty_query = query.is_empty();

        let folder_matches = if self.open_folders.is_empty() {
            Vec::new()
        } else {
            let candidates: Vec<_> = self
                .open_folders
                .iter()
                .enumerate()
                .map(|(id, folder)| StringMatchCandidate::new(id, folder.name.as_ref()))
                .collect();

            match_strings(&candidates, query, match_options)
        };

        let project_group_candidates: Vec<_> = self
            .window_project_groups
            .iter()
            .enumerate()
            .map(|(id, key)| {
                let combined_string = key
                    .path_list()
                    .ordered_paths()
                    .map(|path| path.compact().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .concat();
                StringMatchCandidate::new(id, &combined_string)
            })
            .collect();

        let project_group_matches = match_strings(&project_group_candidates, query, match_options);

        // Build candidates for recent projects (not current, not sibling, not open folder)
        let recent_candidates: Vec<_> = self
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, workspace)| self.is_valid_recent_candidate(workspace, cx))
            .map(|(id, workspace)| {
                let combined_string = workspace
                    .identity_paths
                    .ordered_paths()
                    .map(|path| path.compact().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .concat();
                StringMatchCandidate::new(id, &combined_string)
            })
            .collect();

        let recent_matches = match_strings(&recent_candidates, query, match_options);

        let mut entries = Vec::new();

        if !self.open_folders.is_empty() {
            let matched_folders: Vec<_> = if is_empty_query {
                (0..self.open_folders.len())
                    .map(|i| (i, Vec::new()))
                    .collect()
            } else {
                folder_matches
                    .iter()
                    .map(|m| (m.candidate_id, m.positions.clone()))
                    .collect()
            };

            if !matched_folders.is_empty() {
                entries.push(ProjectPickerEntry::Header("Current Folders".into()));
                for (index, positions) in matched_folders {
                    entries.push(ProjectPickerEntry::OpenFolder { index, positions });
                }
            }
        }

        let has_projects_to_show = if is_empty_query {
            !project_group_candidates.is_empty()
        } else {
            !project_group_matches.is_empty()
        };

        if has_projects_to_show {
            entries.push(ProjectPickerEntry::Header("This Window".into()));

            if is_empty_query {
                for id in 0..self.window_project_groups.len() {
                    entries.push(ProjectPickerEntry::ProjectGroup(StringMatch {
                        candidate_id: id,
                        score: 0.0,
                        positions: Vec::new(),
                        string: Default::default(),
                    }));
                }
            } else {
                for m in project_group_matches {
                    entries.push(ProjectPickerEntry::ProjectGroup(m));
                }
            }
        }

        let has_recent_to_show = if is_empty_query {
            !recent_candidates.is_empty()
        } else {
            !recent_matches.is_empty()
        };

        if has_recent_to_show {
            entries.push(ProjectPickerEntry::Header("Recent Projects".into()));

            if is_empty_query {
                for (id, workspace) in self.workspaces.iter().enumerate() {
                    if self.is_valid_recent_candidate(workspace, cx) {
                        entries.push(ProjectPickerEntry::RecentProject(StringMatch {
                            candidate_id: id,
                            score: 0.0,
                            positions: Vec::new(),
                            string: Default::default(),
                        }));
                    }
                }
            } else {
                for m in recent_matches {
                    entries.push(ProjectPickerEntry::RecentProject(m));
                }
            }
        }

        self.filtered_entries = entries;

        if self.snap_selection_to_first_non_header_match {
            self.selected_index = self
                .filtered_entries
                .iter()
                .position(|e| !matches!(e, ProjectPickerEntry::Header(_)))
                .unwrap_or(0);
        }
        self.snap_selection_to_first_non_header_match = true;
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        match self.filtered_entries.get(self.selected_index) {
            Some(ProjectPickerEntry::OpenFolder { index, .. }) => {
                let Some(folder) = self.open_folders.get(*index) else {
                    return;
                };
                let worktree_id = folder.worktree_id;
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        let git_store = workspace.project().read(cx).git_store().clone();
                        git_store.update(cx, |git_store, cx| {
                            git_store.set_active_repo_for_worktree(worktree_id, cx);
                        });
                    });
                }
                cx.emit(DismissEvent);
            }
            Some(ProjectPickerEntry::ProjectGroup(selected_match)) => {
                let Some(key) = self.window_project_groups.get(selected_match.candidate_id) else {
                    return;
                };

                if secondary && key.host().is_none() && self.window_project_groups.len() >= 2 {
                    move_project_group_to_new_window(key, window, cx);
                    cx.emit(DismissEvent);
                    return;
                }

                let key = key.clone();
                if let Some(handle) = window.window_handle().downcast::<MultiWorkspace>() {
                    cx.defer(move |cx| {
                        // Try to activate an existing workspace for this project group
                        // first, so we preserve the actual worktree paths (which may
                        // differ from the main git worktree paths stored in the key).
                        if let Some(workspace) = handle
                            .update(cx, |multi_workspace, _window, cx| {
                                multi_workspace.last_active_workspace_for_group(&key, cx)
                            })
                            .log_err()
                            .flatten()
                        {
                            handle
                                .update(cx, |multi_workspace, window, cx| {
                                    multi_workspace.activate(workspace, None, window, cx);
                                })
                                .log_err();
                        } else {
                            let path_list = key.path_list().clone();
                            let host = key.host().cloned();
                            if let Some(task) = handle
                                .update(cx, |multi_workspace, window, cx| {
                                    let modal_workspace = multi_workspace.workspace().clone();
                                    multi_workspace.find_or_create_workspace(
                                        path_list,
                                        host,
                                        Some(key.clone()),
                                        move |options, window, cx| {
                                            connect_with_modal(
                                                &modal_workspace,
                                                options,
                                                window,
                                                cx,
                                            )
                                        },
                                        None,
                                        OpenMode::Activate,
                                        None,
                                        window,
                                        cx,
                                    )
                                })
                                .log_err()
                            {
                                task.detach_and_log_err(cx);
                            }
                        }
                    });
                }
                cx.emit(DismissEvent);
            }
            Some(ProjectPickerEntry::RecentProject(selected_match)) => {
                let candidate_id = selected_match.candidate_id;
                self.open_recent_projects(candidate_id, secondary, window, cx);
            }
            _ => {}
        }
    }

    fn dismissed(&mut self, _window: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        let text = if self.workspaces.is_empty() && self.open_folders.is_empty() {
            "Recently opened projects will show up here".into()
        } else {
            "No matches".into()
        };
        Some(text)
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.filtered_entries.get(ix)? {
            ProjectPickerEntry::Header(title) => Some(
                v_flex()
                    .w_full()
                    .gap_1()
                    .when(ix > 0, |this| this.mt_1().child(Divider::horizontal()))
                    .child(ListSubHeader::new(title.clone()).inset(true))
                    .into_any_element(),
            ),
            ProjectPickerEntry::OpenFolder { index, positions } => {
                let folder = self.open_folders.get(*index)?;
                let name = folder.name.clone();
                let path = folder.path.compact();
                let branch = folder.branch.clone();
                let is_active = folder.is_active;
                let worktree_id = folder.worktree_id;
                let positions = positions.clone();
                let show_path = self.style == ProjectPickerStyle::Modal;

                let secondary_actions = h_flex()
                    .gap_1()
                    .child(
                        IconButton::new(("remove-folder", worktree_id.to_usize()), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = self.focus_handle.clone();
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        "Remove Folder from Project",
                                        &RemoveSelected,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(move |picker, _, window, cx| {
                                RecentProjectsDelegate::remove_open_folder(
                                    picker,
                                    worktree_id,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .into_any_element();

                let icon = icon_for_remote_connection(folder.connection_options.as_ref());
                let show_icon = self.filtered_entries_include_remote_project();

                let tooltip_path: SharedString = path.to_string_lossy().to_string().into();
                let tooltip_branch = branch.clone();

                Some(
                    ListItem::new(ix)
                        .toggle_state(selected)
                        .inset(true)
                        .spacing(ListItemSpacing::Sparse)
                        .child(
                            h_flex()
                                .id("open_folder_item")
                                .w_full()
                                .min_w_0()
                                .gap_2p5()
                                .when(show_icon, |this| {
                                    this.child(Icon::new(icon).color(Color::Muted))
                                })
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .child(HighlightedLabel::new(
                                                    name.to_string(),
                                                    positions,
                                                ))
                                                .when_some(branch, |this, branch| {
                                                    this.child(
                                                        Label::new(branch)
                                                            .color(Color::Muted)
                                                            .truncate(),
                                                    )
                                                })
                                                .when(is_active, |this| {
                                                    this.child(
                                                        Icon::new(IconName::Check)
                                                            .size(IconSize::Small)
                                                            .color(Color::Accent),
                                                    )
                                                }),
                                        )
                                        .when(show_path, |this| {
                                            this.child(
                                                Label::new(path.to_string_lossy().to_string())
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            )
                                        }),
                                )
                                .when(!show_path, |this| {
                                    this.tooltip(move |_, cx| {
                                        if let Some(branch) = tooltip_branch.clone() {
                                            Tooltip::with_meta(
                                                format!("{}/{}", name, branch),
                                                None,
                                                tooltip_path.clone(),
                                                cx,
                                            )
                                        } else {
                                            Tooltip::simple(tooltip_path.clone(), cx)
                                        }
                                    })
                                }),
                        )
                        .end_slot(secondary_actions)
                        .show_end_slot_on_hover()
                        .into_any_element(),
                )
            }
            ProjectPickerEntry::ProjectGroup(hit) => {
                let key = self.window_project_groups.get(hit.candidate_id)?;
                let is_active = self.is_active_project_group(key, cx);
                let paths = key.path_list();
                let ordered_paths: Vec<_> = paths
                    .ordered_paths()
                    .map(|p| p.compact().to_string_lossy().to_string())
                    .collect();
                let tooltip_path: SharedString = ordered_paths.join("\n").into();
                let icon = icon_for_project_group(key);
                let show_icon = self.filtered_entries_include_remote_project();
                let path_style = self.path_style_for_project_group(key, window, cx);

                let mut path_start_offset = 0;
                let (match_labels, path_highlights): (Vec<_>, Vec<_>) = paths
                    .ordered_paths()
                    .map(|p| p.compact())
                    .map(|path| {
                        let highlighted_text = highlights_for_path(
                            path.as_ref(),
                            path_style,
                            &hit.positions,
                            path_start_offset,
                        );
                        path_start_offset += highlighted_text.1.text.len();
                        highlighted_text
                    })
                    .unzip();

                let highlighted_match = HighlightedMatchWithPaths {
                    prefix: None,
                    match_label: HighlightedMatch::join(match_labels.into_iter(), ", "),
                    paths: path_highlights,
                    active: is_active,
                };

                let project_group_key = key.clone();
                let is_local = key.host().is_none();
                let has_multiple_groups = self.window_project_groups.len() >= 2;
                let secondary_actions = h_flex()
                    .gap_0p5()
                    .when(is_local && has_multiple_groups, |this| {
                        this.child(
                            IconButton::new("move_to_new_window", IconName::ArrowUpRight)
                                .icon_size(IconSize::Small)
                                .tooltip({
                                    let focus_handle = self.focus_handle.clone();
                                    move |_, cx| {
                                        Tooltip::for_action_in(
                                            "Open in New Window",
                                            &menu::SecondaryConfirm,
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click({
                                    let project_group_key = project_group_key.clone();
                                    cx.listener(move |_picker, _, window, cx| {
                                        cx.stop_propagation();
                                        window.prevent_default();
                                        move_project_group_to_new_window(
                                            &project_group_key,
                                            window,
                                            cx,
                                        );
                                        cx.emit(DismissEvent);
                                    })
                                }),
                        )
                    })
                    .child(
                        IconButton::new("remove_open_project", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = self.focus_handle.clone();
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        "Remove Project from Window",
                                        &RemoveSelected,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click({
                                cx.listener(move |picker, _, window, cx| {
                                    cx.stop_propagation();
                                    window.prevent_default();
                                    picker.delegate.remove_project_group(
                                        project_group_key.clone(),
                                        window,
                                        cx,
                                    );
                                    let query = picker.query(cx);
                                    picker.update_matches(query, window, cx);
                                })
                            }),
                    )
                    .into_any_element();

                Some(
                    ListItem::new(ix)
                        .inset(true)
                        .toggle_state(selected)
                        .spacing(ListItemSpacing::Sparse)
                        .child(
                            h_flex()
                                .id("open_project_info_container")
                                .w_full()
                                .min_w_0()
                                .gap_2p5()
                                .when(show_icon, |this| {
                                    this.child(Icon::new(icon).color(Color::Muted))
                                })
                                .child({
                                    let mut highlighted = highlighted_match;
                                    if !self.render_paths {
                                        highlighted.paths.clear();
                                    }
                                    highlighted.render(window, cx)
                                })
                                .tooltip(Tooltip::text(tooltip_path)),
                        )
                        .end_slot(secondary_actions)
                        .show_end_slot_on_hover()
                        .into_any_element(),
                )
            }
            ProjectPickerEntry::RecentProject(hit) => {
                let workspace = self.workspaces.get(hit.candidate_id)?;
                let path_style = workspace.effective_path_style();
                let location = &workspace.location;
                let raw_paths = &workspace.paths;
                let identity_paths = &workspace.identity_paths;
                let is_local = matches!(location, SerializedWorkspaceLocation::Local);
                let paths_to_add = raw_paths.paths().to_vec();
                let ordered_paths: Vec<_> = identity_paths
                    .ordered_paths()
                    .map(|p| p.compact().to_string_lossy().to_string())
                    .collect();
                let tooltip_path: SharedString = match &location {
                    SerializedWorkspaceLocation::Remote(options) => {
                        let host = options.display_name();
                        if ordered_paths.len() == 1 {
                            format!("{} ({})", ordered_paths[0], host).into()
                        } else {
                            format!("{}\n({})", ordered_paths.join("\n"), host).into()
                        }
                    }
                    _ => ordered_paths.join("\n").into(),
                };

                let mut path_start_offset = 0;
                let (match_labels, paths): (Vec<_>, Vec<_>) = identity_paths
                    .ordered_paths()
                    .map(|p| p.compact())
                    .map(|path| {
                        let highlighted_text = highlights_for_path(
                            path.as_ref(),
                            path_style,
                            &hit.positions,
                            path_start_offset,
                        );
                        path_start_offset += highlighted_text.1.text.len();
                        highlighted_text
                    })
                    .unzip();

                let tooltip_title = if paths.len() > 1 {
                    "Add Folders to this Project"
                } else {
                    "Add Folder to this Project"
                };

                let prefix = match &location {
                    SerializedWorkspaceLocation::Remote(options) => {
                        Some(SharedString::from(options.display_name()))
                    }
                    _ => None,
                };

                let highlighted_match = HighlightedMatchWithPaths {
                    prefix,
                    match_label: HighlightedMatch::join(match_labels.into_iter(), ", "),
                    paths,
                    active: false,
                };

                let focus_handle = self.focus_handle.clone();
                let secondary_confirm_tooltip = if self.create_new_window {
                    "Open Project in This Window"
                } else {
                    "Open Project in New Window"
                };
                let primary_confirm_tooltip = if self.create_new_window {
                    "Open Project in New Window"
                } else {
                    "Open Project in This Window"
                };
                let secondary_confirm_icon = if self.create_new_window {
                    IconName::ThisWindow
                } else {
                    IconName::ArrowUpRight
                };

                let secondary_actions = h_flex()
                    .gap_px()
                    .when(is_local, |this| {
                        this.child(
                            IconButton::new("add_to_workspace", IconName::FolderInclude)
                                .icon_size(IconSize::Small)
                                .tooltip({
                                    let focus_handle = self.focus_handle.clone();
                                    move |_, cx| {
                                        Tooltip::with_meta_in(
                                            tooltip_title,
                                            Some(&AddToWorkspace),
                                            "As a multi-root folder",
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click({
                                    let paths_to_add = paths_to_add.clone();
                                    cx.listener(move |picker, _event, window, cx| {
                                        cx.stop_propagation();
                                        window.prevent_default();
                                        picker.delegate.add_paths_to_project(
                                            paths_to_add.clone(),
                                            window,
                                            cx,
                                        );
                                    })
                                }),
                        )
                    })
                    .child(
                        IconButton::new("alternate_open", secondary_confirm_icon)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        secondary_confirm_tooltip,
                                        &menu::SecondaryConfirm,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                cx.stop_propagation();
                                window.prevent_default();
                                this.delegate.set_selected_index(ix, window, cx);
                                this.delegate.confirm(true, window, cx);
                            })),
                    )
                    .child(
                        IconButton::new("delete", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = self.focus_handle.clone();
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        "Remove from Recent Projects",
                                        &RemoveSelected,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                cx.stop_propagation();
                                window.prevent_default();
                                this.delegate.delete_recent_project(ix, window, cx)
                            })),
                    )
                    .into_any_element();

                let icon = icon_for_remote_connection(match location {
                    SerializedWorkspaceLocation::Local => None,
                    SerializedWorkspaceLocation::Remote(options) => Some(options),
                });
                let show_icon = self.filtered_entries_include_remote_project();

                Some(
                    ListItem::new(ix)
                        .toggle_state(selected)
                        .inset(true)
                        .spacing(ListItemSpacing::Sparse)
                        .child(
                            h_flex()
                                .id("project_info_container")
                                .w_full()
                                .min_w_0()
                                .gap_2p5()
                                .flex_grow_1()
                                .when(show_icon, |this| {
                                    this.child(Icon::new(icon).color(Color::Muted))
                                })
                                .child({
                                    let mut highlighted = highlighted_match;
                                    if !self.render_paths {
                                        highlighted.paths.clear();
                                    }
                                    highlighted.render(window, cx)
                                })
                                .tooltip(move |_, cx| {
                                    Tooltip::with_meta(
                                        primary_confirm_tooltip,
                                        None,
                                        tooltip_path.clone(),
                                        cx,
                                    )
                                }),
                        )
                        .end_slot(secondary_actions)
                        .show_end_slot_on_hover()
                        .into_any_element(),
                )
            }
        }
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let focus_handle = self.focus_handle.clone();
        let popover_style = matches!(self.style, ProjectPickerStyle::Popover);

        let is_already_open_entry = matches!(
            self.filtered_entries.get(self.selected_index),
            Some(ProjectPickerEntry::OpenFolder { .. } | ProjectPickerEntry::ProjectGroup(_))
        );

        let show_move_to_new_window = match self.filtered_entries.get(self.selected_index) {
            Some(ProjectPickerEntry::ProjectGroup(hit)) => {
                self.window_project_groups.len() >= 2
                    && self
                        .window_project_groups
                        .get(hit.candidate_id)
                        .is_some_and(|key| key.host().is_none())
            }
            _ => false,
        };

        if popover_style {
            return Some(
                v_flex()
                    .flex_1()
                    .p_1p5()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child({
                        ButtonLike::new("open_local_folder")
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_1()
                                    .justify_between()
                                    .child(Label::new("Open Local Folders"))
                                    .child(KeyBinding::for_action_in(
                                        &workspace::Open {
                                            create_new_window: Some(self.create_new_window),
                                        },
                                        &focus_handle,
                                        cx,
                                    )),
                            )
                            .on_click({
                                let workspace = self.workspace.clone();
                                let create_new_window = self.create_new_window;
                                move |_, window, cx| {
                                    open_local_project(
                                        workspace.clone(),
                                        create_new_window,
                                        window,
                                        cx,
                                    );
                                }
                            })
                    })
                    .child(
                        ButtonLike::new("open_remote_folder")
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_1()
                                    .justify_between()
                                    .child(Label::new("Open Remote Folder"))
                                    .child(KeyBinding::for_action(
                                        &OpenRemote {
                                            from_existing_connection: false,
                                            create_new_window: Some(self.create_new_window),
                                        },
                                        cx,
                                    )),
                            )
                            .on_click({
                                let create_new_window = self.create_new_window;
                                move |_, window, cx| {
                                    window.dispatch_action(
                                        OpenRemote {
                                            from_existing_connection: false,
                                            create_new_window: Some(create_new_window),
                                        }
                                        .boxed_clone(),
                                        cx,
                                    )
                                }
                            }),
                    )
                    .into_any(),
            );
        }

        let selected_entry = self.filtered_entries.get(self.selected_index);

        let is_current_workspace_entry =
            if let Some(ProjectPickerEntry::ProjectGroup(hit)) = selected_entry {
                self.window_project_groups
                    .get(hit.candidate_id)
                    .is_some_and(|key| self.is_active_project_group(key, cx))
            } else {
                false
            };

        let secondary_footer_actions: Option<AnyElement> = match selected_entry {
            Some(ProjectPickerEntry::OpenFolder { .. }) => Some(
                Button::new("remove_selected", "Remove Folder")
                    .key_binding(KeyBinding::for_action_in(
                        &RemoveSelected,
                        &focus_handle,
                        cx,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(RemoveSelected.boxed_clone(), cx)
                    })
                    .into_any_element(),
            ),
            Some(ProjectPickerEntry::ProjectGroup(_)) if !is_current_workspace_entry => Some(
                Button::new("remove_selected", "Remove from Window")
                    .key_binding(KeyBinding::for_action_in(
                        &RemoveSelected,
                        &focus_handle,
                        cx,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(RemoveSelected.boxed_clone(), cx)
                    })
                    .into_any_element(),
            ),
            Some(ProjectPickerEntry::RecentProject(_)) => Some(
                Button::new("delete_recent", "Remove")
                    .key_binding(KeyBinding::for_action_in(
                        &RemoveSelected,
                        &focus_handle,
                        cx,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(RemoveSelected.boxed_clone(), cx)
                    })
                    .into_any_element(),
            ),
            _ => None,
        };

        Some(
            h_flex()
                .flex_1()
                .p_1p5()
                .gap_1()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when_some(secondary_footer_actions, |this, actions| {
                    this.child(actions)
                })
                .map(|this| {
                    if is_already_open_entry {
                        this.when(show_move_to_new_window, |this| {
                            this.child({
                                let window_project_groups = self.window_project_groups.clone();
                                let selected_index = self.selected_index;
                                let filtered_entries = self.filtered_entries.clone();
                                Button::new("move_to_new_window", "New Window")
                                    .key_binding(KeyBinding::for_action_in(
                                        &menu::SecondaryConfirm,
                                        &focus_handle,
                                        cx,
                                    ))
                                    .on_click(move |_, window, cx| {
                                        let key = match filtered_entries.get(selected_index) {
                                            Some(ProjectPickerEntry::ProjectGroup(hit)) => {
                                                window_project_groups.get(hit.candidate_id).cloned()
                                            }
                                            _ => None,
                                        };
                                        if let Some(key) = key {
                                            move_project_group_to_new_window(&key, window, cx);
                                        }
                                    })
                            })
                        })
                        .child(
                            Button::new("activate", "Activate")
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::Confirm,
                                    &focus_handle,
                                    cx,
                                ))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                                }),
                        )
                    } else if self.create_new_window {
                        this.child(
                            Button::new("open_here", "This Window")
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::SecondaryConfirm,
                                    &focus_handle,
                                    cx,
                                ))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                                }),
                        )
                        .child(
                            Button::new("open_new_window", "Open")
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::Confirm,
                                    &focus_handle,
                                    cx,
                                ))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                                }),
                        )
                    } else {
                        this.child(
                            Button::new("open_new_window", "New Window")
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::SecondaryConfirm,
                                    &focus_handle,
                                    cx,
                                ))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                                }),
                        )
                        .child(
                            Button::new("open_here", "Open")
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::Confirm,
                                    &focus_handle,
                                    cx,
                                ))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                                }),
                        )
                    }
                })
                .child(Divider::vertical())
                .child(
                    PopoverMenu::new("actions-menu-popover")
                        .with_handle(self.actions_menu_handle.clone())
                        .anchor(gpui::Anchor::BottomRight)
                        .offset(gpui::Point {
                            x: px(0.0),
                            y: px(-2.0),
                        })
                        .trigger(
                            Button::new("actions-trigger", "Actions")
                                .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                .key_binding(KeyBinding::for_action_in(
                                    &ToggleActionsMenu,
                                    &focus_handle,
                                    cx,
                                )),
                        )
                        .menu({
                            let focus_handle = focus_handle.clone();
                            let workspace_handle = self.workspace.clone();
                            let create_new_window = self.create_new_window;
                            let open_action = workspace::Open {
                                create_new_window: Some(create_new_window),
                            };
                            let show_add_to_workspace = match selected_entry {
                                Some(ProjectPickerEntry::RecentProject(hit)) => self
                                    .workspaces
                                    .get(hit.candidate_id)
                                    .map(|workspace| {
                                        matches!(
                                            workspace.location,
                                            SerializedWorkspaceLocation::Local
                                        )
                                    })
                                    .unwrap_or(false),
                                _ => false,
                            };

                            move |window, cx| {
                                Some(ContextMenu::build(window, cx, {
                                    let focus_handle = focus_handle.clone();
                                    let workspace_handle = workspace_handle.clone();
                                    let open_action = open_action.clone();
                                    move |menu, _, _| {
                                        menu.context(focus_handle)
                                            .when(show_add_to_workspace, |menu| {
                                                menu.action(
                                                    "Add Folder to this Project",
                                                    AddToWorkspace.boxed_clone(),
                                                )
                                                .separator()
                                            })
                                            .entry(
                                                "Open Local Folders",
                                                Some(open_action.boxed_clone()),
                                                {
                                                    let workspace_handle = workspace_handle.clone();
                                                    move |window, cx| {
                                                        open_local_project(
                                                            workspace_handle.clone(),
                                                            create_new_window,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                },
                                            )
                                            .action(
                                                "Open Remote Folder",
                                                OpenRemote {
                                                    from_existing_connection: false,
                                                    create_new_window: Some(create_new_window),
                                                }
                                                .boxed_clone(),
                                            )
                                    }
                                }))
                            }
                        }),
                )
                .into_any(),
        )
    }
}

fn icon_for_project_group(key: &ProjectGroupKey) -> IconName {
    let host = key.host();
    icon_for_remote_connection(host)
}

pub(crate) fn icon_for_remote_connection(options: Option<&RemoteConnectionOptions>) -> IconName {
    match options {
        None => IconName::Screen,
        Some(options) => match options {
            RemoteConnectionOptions::Ssh(_) => IconName::Server,
            RemoteConnectionOptions::Wsl(_) => IconName::Linux,
            RemoteConnectionOptions::Docker(_) => IconName::Box,
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(_) => IconName::Server,
        },
    }
}

// Compute the highlighted text for the name and path
pub(crate) fn highlights_for_path(
    path: &Path,
    path_style: PathStyle,
    match_positions: &Vec<usize>,
    path_start_offset: usize,
) -> (HighlightedMatch, HighlightedMatch) {
    let path_text = path.to_string_lossy().into_owned();
    let path_byte_len = path_text.len();
    // Get the subset of match highlight positions that line up with the given path.
    // Also adjusts them to start at the path start
    let path_positions = match_positions
        .iter()
        .copied()
        .skip_while(|position| *position < path_start_offset)
        .take_while(|position| *position < path_start_offset + path_byte_len)
        .map(|position| position - path_start_offset)
        .collect::<Vec<_>>();

    // Again subset the highlight positions to just those that line up with the file_name
    // again adjusted to the start of the file_name
    let file_name_text_and_positions = path_style
        .file_name(path)
        .and_then(|file_name| {
            let file_name_text = file_name.to_string_lossy().into_owned();
            let file_name_start_byte = path_text.rfind(&file_name_text)?;
            let highlight_positions = path_positions
                .iter()
                .copied()
                .skip_while(|position| *position < file_name_start_byte)
                .take_while(|position| *position < file_name_start_byte + file_name_text.len())
                .map(|position| position - file_name_start_byte)
                .collect::<Vec<_>>();
            Some(HighlightedMatch {
                text: file_name_text,
                highlight_positions,
                color: Color::Default,
            })
        })
        .unwrap_or_else(|| HighlightedMatch {
            text: path_text.clone(),
            highlight_positions: path_positions.clone(),
            color: Color::Default,
        });

    (
        file_name_text_and_positions,
        HighlightedMatch {
            text: path_text,
            highlight_positions: path_positions,
            color: Color::Default,
        },
    )
}

fn move_project_group_to_new_window(key: &ProjectGroupKey, window: &mut Window, cx: &mut App) {
    if let Some(handle) = window.window_handle().downcast::<MultiWorkspace>() {
        let key = key.clone();
        cx.defer(move |cx| {
            handle
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace
                        .open_project_group_in_new_window(&key, window, cx)
                        .detach_and_log_err(cx);
                })
                .log_err();
        });
    }
}

fn open_local_project(
    workspace: WeakEntity<Workspace>,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut App,
) {
    use gpui::PathPromptOptions;

    let Some(workspace) = workspace.upgrade() else {
        return;
    };

    workspace.update(cx, |workspace, cx| {
        workspace::prompt_for_open_path_and_open(
            workspace,
            workspace.app_state().clone(),
            PathPromptOptions {
                files: true,
                directories: true,
                multiple: true,
                prompt: None,
            },
            if create_new_window {
                OpenPathPromptMode::NewWindow
            } else {
                OpenPathPromptMode::CurrentWindow
            },
            window,
            cx,
        );
    });
}

impl RecentProjectsDelegate {
    fn open_recent_projects(
        &mut self,
        candidate_id: usize,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(candidate_workspace) = self.workspaces.get(candidate_id) else {
            return;
        };

        let replace_current_window = self.create_new_window == secondary;
        let candidate_workspace_id = candidate_workspace.workspace_id;
        let candidate_workspace_location = candidate_workspace.location.clone();
        let candidate_workspace_paths = candidate_workspace.paths.clone();

        workspace.update(cx, |workspace, cx| {
            if workspace.database_id() == Some(candidate_workspace_id) {
                return;
            }
            match candidate_workspace_location {
                SerializedWorkspaceLocation::Local => {
                    let paths = candidate_workspace_paths.paths().to_vec();
                    if replace_current_window {
                        if let Some(handle) = window.window_handle().downcast::<MultiWorkspace>() {
                            cx.defer(move |cx| {
                                if let Some(task) = handle
                                    .update(cx, |multi_workspace, window, cx| {
                                        multi_workspace.open_project(
                                            paths,
                                            OpenMode::Activate,
                                            window,
                                            cx,
                                        )
                                    })
                                    .log_err()
                                {
                                    task.detach_and_log_err(cx);
                                }
                            });
                        }
                        return;
                    } else {
                        workspace
                            .open_workspace_for_paths(OpenMode::NewWindow, paths, window, cx)
                            .detach_and_prompt_err(
                                "Failed to open project",
                                window,
                                cx,
                                |_, _, _| None,
                            );
                    }
                }
                SerializedWorkspaceLocation::Remote(mut connection) => {
                    let app_state = workspace.app_state().clone();
                    let replace_window = if replace_current_window {
                        window.window_handle().downcast::<MultiWorkspace>()
                    } else {
                        None
                    };
                    let open_options = OpenOptions {
                        requesting_window: replace_window,
                        ..Default::default()
                    };
                    if let RemoteConnectionOptions::Ssh(connection) = &mut connection {
                        RemoteSettings::get_global(cx)
                            .fill_connection_options_from_settings(connection);
                    };
                    let paths = candidate_workspace_paths.paths().to_vec();
                    cx.spawn_in(window, async move |_, cx| {
                        open_remote_project(connection.clone(), paths, app_state, open_options, cx)
                            .await
                    })
                    .detach_and_prompt_err(
                        "Failed to open project",
                        window,
                        cx,
                        |_, _, _| None,
                    );
                }
            }
        });
        cx.emit(DismissEvent);
    }

    fn add_paths_to_project(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open_paths_task = workspace.update(cx, |workspace, cx| {
            workspace.open_paths(
                paths,
                OpenOptions {
                    visible: Some(OpenVisible::All),
                    ..Default::default()
                },
                None,
                window,
                cx,
            )
        });
        cx.spawn_in(window, async move |picker, cx| {
            let _result = open_paths_task.await;
            picker
                .update_in(cx, |picker, window, cx| {
                    let Some(workspace) = picker.delegate.workspace.upgrade() else {
                        return;
                    };
                    picker.delegate.open_folders = get_open_folders(workspace.read(cx), cx);
                    let query = picker.query(cx);
                    picker.update_matches(query, window, cx);
                })
                .ok();
        })
        .detach();
    }

    /// Returns the new selection index after the entry at `deleted_index`
    /// is removed.
    ///
    /// - Prefers the nearest entry matching `prefer_section` so the user
    ///   stays in the same section they were navigating.
    /// - Falls back to any other selectable entry so the picker doesn't
    ///   land on a header.
    fn replacement_index_after_deletion(
        &self,
        deleted_index: usize,
        prefer_previous: bool,
        prefer_section: fn(&ProjectPickerEntry) -> bool,
    ) -> Option<usize> {
        let replacement_index = |matches_entry: fn(&ProjectPickerEntry) -> bool| {
            let next_index = self
                .filtered_entries
                .iter()
                .enumerate()
                .skip(deleted_index)
                .find_map(|(index, entry)| matches_entry(entry).then_some(index));
            let previous_index = self
                .filtered_entries
                .iter()
                .enumerate()
                .take(deleted_index.min(self.filtered_entries.len()))
                .rev()
                .find_map(|(index, entry)| matches_entry(entry).then_some(index));

            if prefer_previous {
                previous_index.or(next_index)
            } else {
                next_index.or(previous_index)
            }
        };

        replacement_index(prefer_section).or_else(|| replacement_index(is_selectable_entry))
    }

    fn update_picker_after_recent_project_deletion(
        picker: &mut Picker<Self>,
        deleted_index: usize,
        workspaces: Vec<RecentWorkspace>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let prefer_previous = picker.is_scrolled_to_end() == Some(true);
        picker.delegate.set_workspaces(workspaces);
        picker.delegate.snap_selection_to_first_non_header_match = false;
        picker.update_matches_with_options(
            picker.query(cx),
            ScrollBehavior::PreserveOffset,
            window,
            cx,
        );
        if let Some(replacement_index) = picker.delegate.replacement_index_after_deletion(
            deleted_index,
            prefer_previous,
            |entry| matches!(entry, ProjectPickerEntry::RecentProject(_)),
        ) {
            picker.set_selected_index(replacement_index, None, false, window, cx);
        }
    }

    fn delete_recent_project(
        &self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if let Some(ProjectPickerEntry::RecentProject(selected_match)) =
            self.filtered_entries.get(ix)
        {
            let Some(recent_workspace) = self.workspaces.get(selected_match.candidate_id).cloned()
            else {
                return;
            };
            let fs = self
                .workspace
                .upgrade()
                .map(|ws| ws.read(cx).app_state().fs.clone());
            let db = WorkspaceDb::global(cx);
            cx.spawn_in(window, async move |this, cx| {
                let Some(fs) = fs else { return };
                let deleted_workspace_ids = db
                    .delete_recent_workspace_group(&recent_workspace, fs.as_ref())
                    .await
                    .log_err()
                    .unwrap_or_default();
                let workspaces = db
                    .recent_project_workspaces(fs.as_ref())
                    .await
                    .unwrap_or_default();
                this.update_in(cx, move |picker, window, cx| {
                    Self::update_picker_after_recent_project_deletion(
                        picker, ix, workspaces, window, cx,
                    );
                    // After deleting a project, we want to update the history manager to reflect the change.
                    // But we do not emit a update event when user opens a project, because it's handled in `workspace::load_workspace`.
                    if let Some(history_manager) = HistoryManager::global(cx) {
                        history_manager.update(cx, |this, cx| {
                            for workspace_id in &deleted_workspace_ids {
                                this.delete_history(*workspace_id, cx);
                            }
                        });
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    fn remove_open_folder(
        picker: &mut Picker<Self>,
        worktree_id: WorktreeId,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(workspace) = picker.delegate.workspace.upgrade() else {
            return;
        };

        let old_key = workspace.read(cx).project_group_key(cx);
        workspace.update(cx, |workspace, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                project.remove_worktree(worktree_id, cx);
            });
        });

        let new_key = workspace.read(cx).project_group_key(cx);
        if let Some(entry) = picker
            .delegate
            .window_project_groups
            .iter_mut()
            .find(|key| **key == old_key)
        {
            *entry = new_key;
        }

        picker.delegate.open_folders = get_open_folders(workspace.read(cx), cx);
        let query = picker.query(cx);
        picker.update_matches(query, window, cx);
    }

    fn remove_project_group(
        &mut self,
        key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if let Some(handle) = window.window_handle().downcast::<MultiWorkspace>() {
            let key_for_remove = key.clone();
            cx.defer(move |cx| {
                handle
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace
                            .remove_project_group(&key_for_remove, window, cx)
                            .detach_and_log_err(cx);
                    })
                    .log_err();
            });
        }

        self.window_project_groups.retain(|k| k != &key);
    }

    fn is_current_workspace(
        &self,
        workspace_id: WorkspaceId,
        cx: &mut Context<Picker<Self>>,
    ) -> bool {
        if let Some(workspace) = self.workspace.upgrade() {
            let workspace = workspace.read(cx);
            if Some(workspace_id) == workspace.database_id() {
                return true;
            }
        }

        false
    }

    fn path_style_for_project_group(
        &self,
        key: &ProjectGroupKey,
        window: &Window,
        cx: &App,
    ) -> PathStyle {
        if key.host().is_none() {
            return PathStyle::local();
        }

        // Prefer a loaded workspace's live connection; fall back to the persisted value for
        // groups that haven't connected yet (e.g. restored from a previous session).
        let live_path_style =
            window
                .root::<MultiWorkspace>()
                .flatten()
                .and_then(|multi_workspace| {
                    multi_workspace
                        .read(cx)
                        .workspaces_for_project_group(key, cx)
                        .next()
                        .map(|workspace| workspace.read(cx).path_style(cx))
                });

        live_path_style
            .or_else(|| {
                self.workspaces
                    .iter()
                    .find(|workspace| key.matches_identity(&workspace.project_group_key()))
                    .and_then(|workspace| workspace.path_style)
            })
            .unwrap_or_else(PathStyle::local)
    }

    fn is_active_project_group(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        if let Some(workspace) = self.workspace.upgrade() {
            return workspace.read(cx).project_group_key(cx) == *key;
        }
        false
    }

    fn is_in_current_window_groups(&self, workspace: &RecentWorkspace) -> bool {
        self.window_project_groups
            .iter()
            .any(|key| key.matches_identity(&workspace.project_group_key()))
    }

    fn is_open_folder(&self, workspace: &RecentWorkspace) -> bool {
        if self.open_folders.is_empty() {
            return false;
        }

        let workspace_host = match &workspace.location {
            SerializedWorkspaceLocation::Local => None,
            SerializedWorkspaceLocation::Remote(options) => Some(options),
        };

        for workspace_path in workspace.paths.paths() {
            for open_folder in &self.open_folders {
                if workspace_path == &open_folder.path
                    && workspace_host.map(|o| o.identity())
                        == open_folder
                            .connection_options
                            .as_ref()
                            .map(|o| o.identity())
                {
                    return true;
                }
            }
        }

        false
    }

    fn is_valid_recent_candidate(
        &self,
        workspace: &RecentWorkspace,
        cx: &mut Context<Picker<Self>>,
    ) -> bool {
        !self.is_current_workspace(workspace.workspace_id, cx)
            && !self.is_in_current_window_groups(workspace)
            && !self.is_open_folder(workspace)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use gpui::{TestAppContext, UpdateGlobal, VisualTestContext};

    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::{AppState, OpenPathPromptResult, PathList, open_paths};

    use super::*;

    // Test picker for the empty query:
    //
    //   [0] Header("Current Folders")
    //   [1] OpenFolder(0)
    //   [2] OpenFolder(1)
    //   [3] Header("This Window")
    //   [4] ProjectGroup(0)
    //   [5] ProjectGroup(1)
    //   [6] Header("Recent Projects")
    //   [7..=26] RecentProject(0..=19)
    //
    const RECENT_PROJECT_COUNT: usize = 20;
    const FIRST_RECENT_PROJECT: usize = 7;
    const LAST_RECENT_PROJECT: usize = FIRST_RECENT_PROJECT + RECENT_PROJECT_COUNT - 1;

    fn open_folder(index: usize) -> OpenFolderEntry {
        OpenFolderEntry {
            worktree_id: WorktreeId::from_usize(index),
            name: format!("project-folder-{index}").into(),
            path: PathBuf::from(format!("/current/project-folder-{index}")),
            branch: None,
            is_active: false,
            connection_options: None,
        }
    }

    fn project_group(index: usize) -> ProjectGroupKey {
        ProjectGroupKey::new(
            None,
            PathList::new(&[PathBuf::from(format!("/this-window/project-{index}"))]),
        )
    }

    fn remote_project_group(index: usize) -> ProjectGroupKey {
        ProjectGroupKey::new(
            Some(RemoteConnectionOptions::Mock(
                remote::MockConnectionOptions { id: index as u64 },
            )),
            PathList::new(&[PathBuf::from(format!(
                "/this-window/remote-project-{index}"
            ))]),
        )
    }

    fn recent_workspace(index: usize) -> RecentWorkspace {
        let paths = PathList::new(&[PathBuf::from(format!("/recent/project-{index:02}"))]);
        RecentWorkspace {
            workspace_id: WorkspaceId::from_i64(index as i64),
            location: SerializedWorkspaceLocation::Local,
            paths: paths.clone(),
            identity_paths: paths,
            path_style: Some(PathStyle::local()),
            timestamp: Utc::now(),
        }
    }

    fn recent_workspaces() -> Vec<RecentWorkspace> {
        (0..RECENT_PROJECT_COUNT).map(recent_workspace).collect()
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn build_picker(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Picker<RecentProjectsDelegate>>,
        &mut VisualTestContext,
    ) {
        init_test(cx);
        let (picker, cx) = cx.add_window_view(|window, cx| {
            let mut delegate = RecentProjectsDelegate::new(
                WeakEntity::new_invalid(),
                false,
                cx.focus_handle(),
                vec![open_folder(0), open_folder(1)],
                vec![project_group(0), project_group(1)],
                ProjectPickerStyle::Modal,
            );
            delegate.set_workspaces(recent_workspaces());
            Picker::list(delegate, window, cx)
                .list_measure_all()
                .show_scrollbar(true)
                .max_height(Rems::from_pixels(px(240.0), window))
        });
        draw(cx);
        (picker, cx)
    }

    fn scroll_to_and_select(
        picker: &Entity<Picker<RecentProjectsDelegate>>,
        cx: &mut VisualTestContext,
        index: usize,
    ) -> usize {
        picker.update_in(cx, |picker, window, cx| {
            picker.set_selected_index(index, None, true, window, cx);
        });
        draw(cx);
        picker.update(cx, |picker, _| picker.logical_scroll_top_index())
    }

    fn delete_recent_project_in_picker(
        picker: &Entity<Picker<RecentProjectsDelegate>>,
        cx: &mut VisualTestContext,
        index: usize,
    ) {
        picker.update_in(cx, |picker, window, cx| {
            let Some(ProjectPickerEntry::RecentProject(hit)) =
                picker.delegate.filtered_entries.get(index)
            else {
                panic!("expected entry at {index} to be a recent project");
            };
            let mut workspaces = picker.delegate.workspaces.clone();
            workspaces.remove(hit.candidate_id);
            RecentProjectsDelegate::update_picker_after_recent_project_deletion(
                picker, index, workspaces, window, cx,
            );
        });
    }

    #[track_caller]
    fn assert_scroll_top_is(
        picker: &Entity<Picker<RecentProjectsDelegate>>,
        cx: &mut VisualTestContext,
        expected: usize,
        phase: &str,
    ) {
        picker.update(cx, |picker, _| {
            assert_eq!(
                picker.logical_scroll_top_index(),
                expected,
                "scroll top should remain at {expected} ({phase})"
            );
            assert_selected_entry_is_recent_project(picker);
        });
    }

    #[track_caller]
    fn assert_pinned_to_bottom(
        picker: &Entity<Picker<RecentProjectsDelegate>>,
        cx: &mut VisualTestContext,
        phase: &str,
    ) {
        picker.update(cx, |picker, _| {
            assert_eq!(
                picker.is_scrolled_to_end(),
                Some(true),
                "picker should remain pinned to the bottom ({phase})"
            );
            assert!(
                picker.logical_scroll_top_index() > 0,
                "picker should not jump to the top while pinned to the bottom ({phase})"
            );
            assert_selected_entry_is_recent_project(picker);
        });
    }

    #[track_caller]
    fn assert_selected_entry_is_recent_project(picker: &Picker<RecentProjectsDelegate>) {
        assert!(matches!(
            picker
                .delegate
                .filtered_entries
                .get(picker.delegate.selected_index),
            Some(ProjectPickerEntry::RecentProject(_))
        ));
    }

    #[gpui::test]
    fn this_window_project_icons_use_each_project_group_host(cx: &mut TestAppContext) {
        init_test(cx);

        let mut delegate = RecentProjectsDelegate::new(
            WeakEntity::new_invalid(),
            false,
            cx.update(|cx| cx.focus_handle()),
            Vec::new(),
            vec![project_group(0), remote_project_group(1)],
            ProjectPickerStyle::Modal,
        );
        delegate.filtered_entries = vec![
            ProjectPickerEntry::ProjectGroup(StringMatch {
                candidate_id: 0,
                score: 0.0,
                positions: Vec::new(),
                string: Default::default(),
            }),
            ProjectPickerEntry::ProjectGroup(StringMatch {
                candidate_id: 1,
                score: 0.0,
                positions: Vec::new(),
                string: Default::default(),
            }),
        ];

        assert!(!delegate.entry_is_remote_project(&delegate.filtered_entries[0]));
        assert!(delegate.entry_is_remote_project(&delegate.filtered_entries[1]));
        assert!(delegate.filtered_entries_include_remote_project());
        assert_eq!(
            icon_for_project_group(&delegate.window_project_groups[0]),
            IconName::Screen
        );
        assert_eq!(
            icon_for_project_group(&delegate.window_project_groups[1]),
            IconName::Server
        );
    }

    #[gpui::test]
    fn is_open_folder_distinguishes_local_and_remote(cx: &mut TestAppContext) {
        init_test(cx);

        let shared_path = PathBuf::from("/repo");
        let local_open_folder = OpenFolderEntry {
            worktree_id: WorktreeId::from_usize(0),
            name: "repo".into(),
            path: shared_path.clone(),
            branch: None,
            is_active: false,
            connection_options: None,
        };

        let delegate = RecentProjectsDelegate::new(
            WeakEntity::new_invalid(),
            false,
            cx.update(|cx| cx.focus_handle()),
            vec![local_open_folder],
            Vec::new(),
            ProjectPickerStyle::Modal,
        );

        let paths = PathList::new(&[shared_path]);
        let local_workspace = RecentWorkspace {
            workspace_id: WorkspaceId::from_i64(1),
            location: SerializedWorkspaceLocation::Local,
            paths: paths.clone(),
            identity_paths: paths.clone(),
            path_style: Some(PathStyle::local()),
            timestamp: Utc::now(),
        };
        let remote_workspace = RecentWorkspace {
            workspace_id: WorkspaceId::from_i64(2),
            location: SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Mock(
                remote::MockConnectionOptions { id: 0 },
            )),
            paths: paths.clone(),
            identity_paths: paths,
            path_style: Some(PathStyle::local()),
            timestamp: Utc::now(),
        };

        // A local open folder should hide only the matching local recent
        // project, not a remote checkout that shares the same path.
        assert!(delegate.is_open_folder(&local_workspace));
        assert!(!delegate.is_open_folder(&remote_workspace));
    }

    #[gpui::test]
    fn deleting_top_recent_project_preserves_scroll_position(cx: &mut TestAppContext) {
        let target = FIRST_RECENT_PROJECT;
        let (picker, cx) = build_picker(cx);
        let scroll_top = scroll_to_and_select(&picker, cx, target);
        assert!(
            scroll_top > 0,
            "test should start scrolled away from the top"
        );

        delete_recent_project_in_picker(&picker, cx, target);
        assert_scroll_top_is(&picker, cx, scroll_top, "after delete");

        // The picker re-runs layout on the next frame; the scroll position
        // must still be preserved after that redraw.
        draw(cx);
        assert_scroll_top_is(&picker, cx, scroll_top, "after redraw");
    }

    #[gpui::test]
    fn deleting_middle_recent_project_preserves_scroll_position(cx: &mut TestAppContext) {
        let target = FIRST_RECENT_PROJECT + RECENT_PROJECT_COUNT / 2;
        let (picker, cx) = build_picker(cx);
        let scroll_top = scroll_to_and_select(&picker, cx, target);
        assert!(
            scroll_top > 0,
            "test should start scrolled away from the top"
        );

        delete_recent_project_in_picker(&picker, cx, target);
        assert_scroll_top_is(&picker, cx, scroll_top, "after delete");

        draw(cx);
        assert_scroll_top_is(&picker, cx, scroll_top, "after redraw");
    }

    #[gpui::test]
    fn deleting_last_recent_project_preserves_scroll_position(cx: &mut TestAppContext) {
        let target = LAST_RECENT_PROJECT;
        let (picker, cx) = build_picker(cx);
        scroll_to_and_select(&picker, cx, target);

        picker.update(cx, |picker, _| {
            assert_eq!(
                picker.is_scrolled_to_end(),
                Some(true),
                "selecting the last entry should leave the picker pinned to the bottom"
            );
        });

        delete_recent_project_in_picker(&picker, cx, target);
        assert_pinned_to_bottom(&picker, cx, "after delete");

        draw(cx);
        assert_pinned_to_bottom(&picker, cx, "after redraw");
    }

    #[gpui::test]
    async fn test_open_dev_container_action_with_single_config(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    ".devcontainer": {
                        "devcontainer.json": "{}"
                    },
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }),
            )
            .await;

        // Open a file path (not a directory) so that the worktree root is a
        // file. This means `active_project_directory` returns `None`, which
        // causes `DevContainerContext::from_project` to return `None`,
        // preventing `open_dev_container` from spawning real I/O (docker
        // commands, shell environment loading) that is incompatible with the
        // test scheduler. The modal is still created and the re-entrancy
        // guard that this test validates is still exercised.
        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/project/src/main.rs"))],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        cx.run_until_parked();

        // This dispatch triggers with_active_or_new_workspace -> MultiWorkspace::update
        // -> Workspace::update -> toggle_modal -> new_dev_container.
        // Before the fix, this panicked with "cannot read workspace::Workspace while
        // it is already being updated" because new_dev_container and open_dev_container
        // tried to read the Workspace entity through a WeakEntity handle while it was
        // already leased by the outer update.
        cx.dispatch_action(*multi_workspace, OpenDevContainer);

        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                let modal = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_modal::<RemoteServerProjects>(cx);
                assert!(
                    modal.is_some(),
                    "Dev container modal should be open after dispatching OpenDevContainer"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_open_dev_container_action_with_multiple_configs(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    ".devcontainer": {
                        "rust": {
                            "devcontainer.json": "{}"
                        },
                        "python": {
                            "devcontainer.json": "{}"
                        }
                    },
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/project"))],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        cx.run_until_parked();

        cx.dispatch_action(*multi_workspace, OpenDevContainer);

        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                let modal = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_modal::<RemoteServerProjects>(cx);
                assert!(
                    modal.is_some(),
                    "Dev container modal should be open after dispatching OpenDevContainer with multiple configs"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_open_local_project_reuses_multi_workspace_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        // Disable system path prompts so the injected mock is used.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.use_system_path_prompts = Some(false);
                });
            });
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/initial-project"),
                json!({ "src": { "main.rs": "" } }),
            )
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/new-project"), json!({ "lib": { "mod.rs": "" } }))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/initial-project"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let initial_window_count = cx.update(|cx| cx.windows().len());
        assert_eq!(initial_window_count, 1);

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        cx.run_until_parked();

        let workspace = multi_workspace
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // Set up the prompt mock to return the new project path.
        workspace.update(cx, |workspace, _cx| {
            workspace.set_prompt_for_open_path(Box::new(|_, _, mode, _, _| {
                let (tx, rx) = futures::channel::oneshot::channel();
                tx.send(Some(OpenPathPromptResult {
                    paths: vec![PathBuf::from(path!("/new-project"))],
                    open_in_new_window: mode == OpenPathPromptMode::NewWindow,
                }))
                .ok();
                rx
            }));
        });

        // Call open_local_project with create_new_window: false.
        let weak_workspace = workspace.downgrade();
        multi_workspace
            .update(cx, |_, window, cx| {
                open_local_project(weak_workspace, false, window, cx);
            })
            .unwrap();

        cx.run_until_parked();

        // Should NOT have opened a new window.
        let final_window_count = cx.update(|cx| cx.windows().len());
        assert_eq!(
            final_window_count, initial_window_count,
            "open_local_project with create_new_window=false should reuse the current multi-workspace window"
        );
    }

    #[gpui::test]
    async fn test_open_local_project_new_window_creates_new_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        // Disable system path prompts so the injected mock is used.
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.use_system_path_prompts = Some(false);
                });
            });
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/initial-project"),
                json!({ "src": { "main.rs": "" } }),
            )
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/new-project"), json!({ "lib": { "mod.rs": "" } }))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/initial-project"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let initial_window_count = cx.update(|cx| cx.windows().len());
        assert_eq!(initial_window_count, 1);

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        cx.run_until_parked();

        let workspace = multi_workspace
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        // Set up the prompt mock to return the new project path.
        workspace.update(cx, |workspace, _cx| {
            workspace.set_prompt_for_open_path(Box::new(|_, _, mode, _, _| {
                let (tx, rx) = futures::channel::oneshot::channel();
                tx.send(Some(OpenPathPromptResult {
                    paths: vec![PathBuf::from(path!("/new-project"))],
                    open_in_new_window: mode == OpenPathPromptMode::NewWindow,
                }))
                .ok();
                rx
            }));
        });

        // Call open_local_project with create_new_window: true.
        let weak_workspace = workspace.downgrade();
        multi_workspace
            .update(cx, |_, window, cx| {
                open_local_project(weak_workspace, true, window, cx);
            })
            .unwrap();

        cx.run_until_parked();

        // Should have opened a new window.
        let final_window_count = cx.update(|cx| cx.windows().len());
        assert_eq!(
            final_window_count,
            initial_window_count + 1,
            "open_local_project with create_new_window=true should open a new window"
        );
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    #[gpui::test]
    async fn test_remote_project_group_confirm_does_not_create_local_workspace(
        cx: &mut TestAppContext,
    ) {
        // Regression test: confirming a ProjectGroup entry with a remote host
        // should call find_or_create_workspace with the host, not
        // find_or_create_local_workspace.
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree("/local", json!({}))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from("/local")],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        cx.run_until_parked();

        let mw = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let remote_key = remote_project_group(1);

        // Get workspace info via WindowHandle::read_with (returns Result)
        let (workspace, groups, fh) = mw
            .read_with(cx, |mw, _cx| {
                let ws = mw.workspace().clone();
                (
                    ws.clone(),
                    mw.project_group_keys(),
                    ws.read(_cx).focus_handle(_cx),
                )
            })
            .unwrap();

        let mut augmented_groups = groups.clone();
        augmented_groups.push(remote_key.clone());

        // Create the popover (same as the title bar does)
        let popover: Entity<RecentProjects> = cx.update(|cx| {
            let window = cx.windows()[0];
            window
                .update(cx, |_, window, cx| {
                    RecentProjects::popover(
                        workspace.downgrade(),
                        augmented_groups,
                        Some(false),
                        fh,
                        window,
                        cx,
                    )
                })
                .unwrap()
        });

        cx.run_until_parked();

        // Get the picker from the popover
        let picker: Entity<Picker<RecentProjectsDelegate>> = cx.update(|cx| {
            let window = cx.windows()[0];
            window
                .update(cx, |_, _window, cx| popover.read(cx).picker.clone())
                .unwrap()
        });

        cx.run_until_parked();

        // Find the remote project group entry index via Entity::read_with (no unwrap)
        let filtered = picker.read_with(cx, |p, _| p.delegate.filtered_entries.clone());
        let remote_idx = filtered
            .iter()
            .position(|entry| {
                matches!(entry, ProjectPickerEntry::ProjectGroup(m) if m.candidate_id == groups.len())
            })
            .expect("remote project group entry should exist");

        // Select and confirm the remote entry via Entity::update
        let _ = cx.update(|cx| {
            let window = cx.windows()[0];
            window.update(cx, |_, window, cx| {
                picker.update(cx, |picker, cx| {
                    picker.delegate.set_selected_index(remote_idx, window, cx);
                    picker.delegate.confirm(false, window, cx);
                });
            })
        });

        cx.run_until_parked();

        // Verify no local workspace was created for the remote paths
        let has_local = mw
            .read_with(cx, |mw, cx| {
                mw.workspace_for_paths(remote_key.path_list(), None, cx)
                    .is_some()
            })
            .unwrap();
        assert!(
            !has_local,
            "remote project group confirm should not create a local workspace"
        );
    }

    #[gpui::test]
    async fn test_remove_open_folder_rekeys_this_window_group(cx: &mut TestAppContext) {
        // Regression test: removing a folder from the active project while the
        // picker is open must update the "This Window" group so it no longer
        // lists the removed folder.
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/a"), json!({ "1.txt": "" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/b"), json!({ "2.txt": "" }))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/a")), PathBuf::from(path!("/b"))],
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();

        let mw = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let (workspace, active_key, fh) = mw
            .read_with(cx, |mw, cx| {
                let ws = mw.workspace().clone();
                (
                    ws.clone(),
                    ws.read(cx).project_group_key(cx),
                    ws.read(cx).focus_handle(cx),
                )
            })
            .unwrap();

        assert_eq!(
            active_key.path_list().paths().len(),
            2,
            "group should span both folders before removal"
        );
        let groups = vec![active_key];

        let popover: Entity<RecentProjects> = cx.update(|cx| {
            let window = cx.windows()[0];
            window
                .update(cx, |_, window, cx| {
                    RecentProjects::popover(
                        workspace.downgrade(),
                        groups,
                        Some(false),
                        fh,
                        window,
                        cx,
                    )
                })
                .unwrap()
        });
        cx.run_until_parked();

        let picker: Entity<Picker<RecentProjectsDelegate>> = cx.update(|cx| {
            let window = cx.windows()[0];
            window
                .update(cx, |_, _window, cx| popover.read(cx).picker.clone())
                .unwrap()
        });
        cx.run_until_parked();

        let a_worktree_id = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .find(|wt| wt.read(cx).abs_path().ends_with("a"))
                    .map(|wt| wt.read(cx).id())
            })
            .expect("a worktree should exist");

        cx.update(|cx| {
            let window = cx.windows()[0];
            window
                .update(cx, |_, window, cx| {
                    picker.update(cx, |picker, cx| {
                        RecentProjectsDelegate::remove_open_folder(
                            picker,
                            a_worktree_id,
                            window,
                            cx,
                        );
                    });
                })
                .unwrap();
        });
        cx.run_until_parked();

        let groups_after = picker.read_with(cx, |picker, _| {
            picker.delegate.window_project_groups.clone()
        });
        assert!(
            !groups_after.iter().any(|key| key
                .path_list()
                .paths()
                .iter()
                .any(|path| path.ends_with("a"))),
            "the removed folder should no longer appear in any This Window group, got {groups_after:?}"
        );
    }

    #[test]
    fn test_highlights_for_path() {
        // path should have name fallback
        let path = Path::new(r"C:\");
        let (name_highlight, path_highlight) =
            highlights_for_path(path, PathStyle::Windows, &vec![], 0);
        assert_eq!(name_highlight.text, path_highlight.text);

        let path = Path::new(r"C:\éx\");
        let (name_highlight, path_highlight) = highlights_for_path(
            path,
            PathStyle::Windows,
            &vec![3], // with é as the input character to match
            0,
        );
        assert_eq!(name_highlight.text, String::from("éx"));
        assert_eq!(name_highlight.highlight_positions, vec![0]);
        assert_eq!(path_highlight.text, String::from(r"C:\éx\"));
        assert_eq!(path_highlight.highlight_positions, vec![3]);
    }
}
