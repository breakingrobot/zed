use crate::{
    remote_connections::{
        Connection, RemoteConnectionModal, RemoteConnectionPrompt, RemoteSettings, SshConnection,
        SshConnectionHeader, connect, determine_paths_with_positions, open_remote_project,
    },
    ssh_config::parse_ssh_config_hosts,
};
mod filter;

use dev_container::{
    DevContainerBuildMode, DevContainerConfig, DevContainerContext, DevContainerHost,
    ForwardedCredentials, LateEvent, LifecycleCredentials, find_devcontainer_configs,
    find_repository_configurations, repository_configuration_paths,
    start_dev_container_with_config,
};
use editor::Editor;
use extension_host::ExtensionStore;
use filter::{FilterData, FilteredServer};
use futures::{
    FutureExt, StreamExt as _,
    channel::{mpsc, oneshot},
    future::{BoxFuture, Shared},
};
use gpui::{
    Action, AnyElement, App, ClipboardItem, Context, DismissEvent, Entity, EntityId, EventEmitter,
    FocusHandle, Focusable, Global, PromptLevel, Subscription, Task, TaskExt, WeakEntity, Window,
};
use log::{debug, info};
use open_path_prompt::OpenPathDelegate;
use paths::{global_ssh_config_file, user_ssh_config_file};
use picker::{Picker, PickerDelegate, PickerEditorPosition};
use project::{
    Fs, Project,
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use remote::{
    DockerConnectionOptions, RemoteClient, RemoteConnection, RemoteConnectionOptions,
    SshConnectionOptions, WslConnectionOptions, remote_client::ConnectionIdentifier,
};
use settings::{
    RemoteProject, RemoteSettingsContent, Settings as _, SettingsStore, update_settings_file,
    watch_config_file,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::BTreeSet,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
};

use ui::{
    CommonAnimationExt, HighlightedLabel, IconButtonShape, KeyBinding, ListItem, ListSeparator,
    ModalHeader, Navigable, NavigableEntry, Tooltip, prelude::*,
};
use util::{
    ResultExt,
    paths::{PathStyle, RemotePathBuf},
    rel_path::RelPath,
};
use workspace::{
    AppState, DismissDecision, ModalView, MultiWorkspace, OpenOptions, RemovalIntent, Toast,
    Workspace,
    notifications::{
        DetachAndPromptErr, NotificationId, simple_message_notification::MessageNotification,
    },
    open_remote_project_with_existing_connection,
};
use zed_actions::{OpenDevContainer, ShowDevContainerLog};

type CredentialsRequest = (
    DockerConnectionOptions,
    oneshot::Sender<anyhow::Result<ForwardedCredentials>>,
);

/// Gives the lifecycle commands of a dev container the credentials of this
/// machine through a connection to the container, made on the foreground.
struct ConnectionCredentials {
    requests: mpsc::UnboundedSender<CredentialsRequest>,
}

impl LifecycleCredentials for ConnectionCredentials {
    fn forward(
        &self,
        container: DockerConnectionOptions,
    ) -> BoxFuture<'static, anyhow::Result<ForwardedCredentials>> {
        let (response_tx, response_rx) = oneshot::channel();
        let sent = self.requests.unbounded_send((container, response_tx));
        async move {
            sent.map_err(|_| anyhow::anyhow!("the dev container is no longer being opened"))?;
            response_rx.await?
        }
        .boxed()
    }
}

/// The dev container configurations of a project: its own, or else the ones
/// kept for its repository in the folders of
/// `dev_container_repository_configuration_paths`.
pub(crate) fn dev_container_configs(
    project: &Entity<Project>,
    cx: &App,
) -> Task<Vec<DevContainerConfig>> {
    let project = project.read(cx);
    let configs = find_devcontainer_configs(project, cx);
    // The configuration folders are on this machine, where the container of
    // a project of another machine is not created.
    if !configs.is_empty() || !project.is_local() {
        return Task::ready(configs);
    }
    let configuration_paths = repository_configuration_paths(cx);
    let remote_urls = repository_remote_urls(project, cx);
    if configuration_paths.is_empty() || remote_urls.is_empty() {
        return Task::ready(configs);
    }
    let fs = project.fs().clone();
    cx.background_spawn(async move {
        find_repository_configurations(fs.as_ref(), &configuration_paths, &remote_urls).await
    })
}

/// The URLs of the remotes of the repository that holds the first folder of
/// the project, which name the dev container configurations kept for it
/// outside of the repository.
pub(crate) fn repository_remote_urls(project: &Project, cx: &App) -> Vec<String> {
    let Some(project_directory) = project
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path())
    else {
        return Vec::new();
    };
    project
        .repositories(cx)
        .values()
        .map(|repository| repository.read(cx))
        .filter(|repository| project_directory.starts_with(&repository.work_directory_abs_path))
        .max_by_key(|repository| repository.work_directory_abs_path.components().count())
        .into_iter()
        .flat_map(|repository| {
            [
                repository.remote_origin_url.clone(),
                repository.remote_upstream_url.clone(),
            ]
        })
        .flatten()
        .collect()
}

/// Creating a dev container runs commands of the project on this machine,
/// like its `initializeCommand` and the build of its image, so only a
/// trusted project is opened in one.
pub(crate) fn project_is_trusted(project: &Entity<Project>, cx: &mut App) -> bool {
    let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) else {
        return true;
    };
    let worktree_store = project.read(cx).worktree_store();
    let worktree_ids = worktree_store
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).id())
        .collect::<Vec<_>>();
    trusted_worktrees.update(cx, |trusted_worktrees, cx| {
        worktree_ids
            .into_iter()
            .all(|worktree_id| trusted_worktrees.can_trust(&worktree_store, worktree_id, cx))
    })
}

/// The workspaces of the window in containers that the container of
/// `workspace` replaced, as a rebuild does: they would only fail to connect
/// to a container that no longer exists.
fn replaced_dev_container_workspaces(
    multi_workspace: &MultiWorkspace,
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Vec<Entity<Workspace>> {
    let container_and_folders = |workspace: &Entity<Workspace>| {
        let project = workspace.read(cx).project().read(cx);
        let Some(RemoteConnectionOptions::Docker(container)) =
            project.remote_connection_options(cx)
        else {
            return None;
        };
        let folders = project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>();
        Some((container, folders))
    };
    let Some((container, folders)) = container_and_folders(workspace) else {
        return Vec::new();
    };
    multi_workspace
        .workspaces()
        .filter(|other| {
            container_and_folders(other).is_some_and(|(other_container, other_folders)| {
                other_container.container_id != container.container_id
                    && other_container.name == container.name
                    && other_container.host == container.host
                    && other_folders == folders
            })
        })
        .cloned()
        .collect()
}

fn trust_project_directory(project: &Entity<Project>, directory: PathBuf, cx: &mut App) {
    let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) else {
        return;
    };
    let worktree_store = project.read(cx).worktree_store();
    trusted_worktrees.update(cx, |trusted_worktrees, cx| {
        trusted_worktrees.trust(
            &worktree_store,
            [PathTrust::AbsPath(directory)].into_iter().collect(),
            cx,
        );
    });
}

async fn serve_lifecycle_credentials(
    mut requests: mpsc::UnboundedReceiver<CredentialsRequest>,
    connections: Rc<RefCell<Vec<Arc<dyn RemoteConnection>>>>,
    cx: &mut gpui::AsyncApp,
) {
    while let Some((container, response_tx)) = requests.next().await {
        let connection = remote_connection::connect_in_background(
            RemoteConnectionOptions::Docker(container),
            cx,
        )
        .await;
        let credentials = connection.and_then(|connection| {
            let credentials =
                connection.forward_credentials(&format!("lifecycle {}", std::process::id()))?;
            connections.borrow_mut().push(connection.clone());
            Ok(ForwardedCredentials {
                environment: credentials.environment.iter().cloned().collect(),
                forwarding: Box::new((credentials, connection)),
            })
        });
        response_tx.send(credentials).ok();
    }
}

pub struct RemoteServerProjects {
    mode: Mode,
    focus_handle: FocusHandle,
    default_picker: Entity<Picker<RemoteServerPickerDelegate>>,
    workspace: WeakEntity<Workspace>,
    retained_connections: Vec<Entity<RemoteClient>>,
    ssh_config_updates: Task<()>,
    ssh_config_servers: BTreeSet<SharedString>,
    create_new_window: bool,
    dev_container_picker: Option<Entity<Picker<DevContainerPickerDelegate>>>,
    dev_container_build_mode: DevContainerBuildMode,
    _subscriptions: Vec<Subscription>,
    allow_dismissal: bool,
    /// Whether the dev container is created without this modal, which was
    /// dismissed while creating it.
    creates_dev_container_in_background: bool,
    /// The configuration the last dev container was created from, to try
    /// again with when that fails.
    last_dev_container_config: Option<DevContainerConfig>,
}

struct CreateRemoteServer {
    address_editor: Entity<Editor>,
    address_error: Option<SharedString>,
    ssh_prompt: Option<Entity<RemoteConnectionPrompt>>,
    _creating: Option<Task<Option<()>>>,
}

impl CreateRemoteServer {
    fn new(window: &mut Window, cx: &mut App) -> Self {
        let address_editor = cx.new(|cx| Editor::single_line(window, cx));
        address_editor.update(cx, |this, cx| {
            this.focus_handle(cx).focus(window, cx);
        });
        Self {
            address_editor,
            address_error: None,
            ssh_prompt: None,
            _creating: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum DevContainerCreationProgress {
    SelectingConfig,
    Creating,
    Error(String),
}

#[derive(Clone)]
struct CreateRemoteDevContainer {
    retry_entry: NavigableEntry,
    edit_configuration_entry: NavigableEntry,
    view_logs_entry: NavigableEntry,
    back_entry: NavigableEntry,
    progress: DevContainerCreationProgress,
}

impl CreateRemoteDevContainer {
    fn new(progress: DevContainerCreationProgress, cx: &mut Context<RemoteServerProjects>) -> Self {
        Self {
            retry_entry: NavigableEntry::focusable(cx),
            edit_configuration_entry: NavigableEntry::focusable(cx),
            view_logs_entry: NavigableEntry::focusable(cx),
            back_entry: NavigableEntry::focusable(cx),
            progress,
        }
    }
}

#[cfg(target_os = "windows")]
struct AddWslDistro {
    picker: Entity<Picker<crate::wsl_picker::WslPickerDelegate>>,
    connection_prompt: Option<Entity<RemoteConnectionPrompt>>,
    _creating: Option<Task<()>>,
}

#[cfg(target_os = "windows")]
impl AddWslDistro {
    fn new(window: &mut Window, cx: &mut Context<RemoteServerProjects>) -> Self {
        use crate::wsl_picker::{WslDistroSelected, WslPickerDelegate, WslPickerDismissed};

        let delegate = WslPickerDelegate::new();
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded());

        cx.subscribe_in(
            &picker,
            window,
            |this, _, _: &WslDistroSelected, window, cx| {
                this.confirm(&menu::Confirm, window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &picker,
            window,
            |this, _, _: &WslPickerDismissed, window, cx| {
                this.cancel(&menu::Cancel, window, cx);
            },
        )
        .detach();

        AddWslDistro {
            picker,
            connection_prompt: None,
            _creating: None,
        }
    }
}

enum ProjectPickerData {
    Ssh {
        connection_string: SharedString,
        nickname: Option<SharedString>,
    },
    Wsl {
        distro_name: SharedString,
    },
}

struct ProjectPicker {
    data: ProjectPickerData,
    picker: Entity<Picker<OpenPathDelegate>>,
    _path_task: Shared<Task<Option<()>>>,
}

struct EditNicknameState {
    index: SshServerIndex,
    editor: Entity<Editor>,
}

struct DevContainerPickerDelegate {
    selected_index: usize,
    candidates: Vec<DevContainerConfig>,
    matching_candidates: Vec<DevContainerConfig>,
    parent_modal: WeakEntity<RemoteServerProjects>,
}
impl DevContainerPickerDelegate {
    fn new(
        candidates: Vec<DevContainerConfig>,
        parent_modal: WeakEntity<RemoteServerProjects>,
    ) -> Self {
        Self {
            selected_index: 0,
            matching_candidates: candidates.clone(),
            candidates,
            parent_modal,
        }
    }
}

impl PickerDelegate for DevContainerPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "remote dev container picker"
    }

    fn match_count(&self) -> usize {
        self.matching_candidates.len()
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

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select Dev Container Configuration".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query_lower = query.to_lowercase();
        self.matching_candidates = self
            .candidates
            .iter()
            .filter(|c| {
                c.name.to_lowercase().contains(&query_lower)
                    || c.config_path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&query_lower)
            })
            .cloned()
            .collect();

        self.selected_index = std::cmp::min(
            self.selected_index,
            self.matching_candidates.len().saturating_sub(1),
        );

        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let selected_config = self.matching_candidates.get(self.selected_index).cloned();
        self.parent_modal
            .update(cx, move |modal, cx| {
                if secondary {
                    modal.edit_in_dev_container_json(selected_config.clone(), window, cx);
                } else {
                    modal.create_dev_container_of_project(selected_config, window, cx);
                }
            })
            .ok();
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.parent_modal
            .update(cx, |modal, cx| {
                modal.cancel(&menu::Cancel, window, cx);
            })
            .ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let candidate = self.matching_candidates.get(ix)?;
        let config_path = candidate.config_path.display().to_string();
        Some(
            ListItem::new(SharedString::from(format!("li-devcontainer-config-{}", ix)))
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::FileToml).color(Color::Muted))
                .child(
                    v_flex().child(Label::new(candidate.name.clone())).child(
                        Label::new(config_path)
                            .size(ui::LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_1()
                .justify_start()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("run-action", "Start Dev Container")
                        .key_binding(
                            KeyBinding::for_action(&menu::Confirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .child(
                    Button::new("run-action-secondary", "Open devcontainer.json")
                        .key_binding(
                            KeyBinding::for_action(&menu::SecondaryConfirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        }),
                )
                .into_any_element(),
        )
    }
}

impl EditNicknameState {
    fn new(index: SshServerIndex, window: &mut Window, cx: &mut App) -> Self {
        let this = Self {
            index,
            editor: cx.new(|cx| Editor::single_line(window, cx)),
        };
        let starting_text = RemoteSettings::get_global(cx)
            .ssh_connections()
            .nth(index.0)
            .and_then(|state| state.nickname)
            .filter(|text| !text.is_empty());
        this.editor.update(cx, |this, cx| {
            this.set_placeholder_text("Add a nickname for this server", window, cx);
            if let Some(starting_text) = starting_text {
                this.set_text(starting_text, window, cx);
            }
        });
        this.editor.focus_handle(cx).focus(window, cx);
        this
    }
}

impl Focusable for ProjectPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl ProjectPicker {
    fn new(
        create_new_window: bool,
        index: ServerIndex,
        connection: RemoteConnectionOptions,
        project: Entity<Project>,
        home_dir: RemotePathBuf,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<RemoteServerProjects>,
    ) -> Entity<Self> {
        let (tx, rx) = oneshot::channel();
        let lister = project::DirectoryLister::Project(project.clone());
        // The project is freshly connected and has no worktrees yet, so resolve
        // `./` and `../` against the remote home directory, never the client's cwd.
        let relative_to = PathBuf::from(home_dir.to_string());
        let delegate = open_path_prompt::OpenPathDelegate::new(tx, lister, false, relative_to, cx)
            .show_hidden();

        let picker = cx.new(|cx| {
            let picker = Picker::uniform_list(delegate, window, cx).embedded();
            picker.set_query(&home_dir.to_string(), window, cx);
            picker
        });

        let data = match &connection {
            RemoteConnectionOptions::Ssh(connection) => ProjectPickerData::Ssh {
                connection_string: connection.connection_string().into(),
                nickname: connection.nickname.clone().map(|nick| nick.into()),
            },
            RemoteConnectionOptions::Wsl(connection) => ProjectPickerData::Wsl {
                distro_name: connection.distro_name.clone().into(),
            },
            RemoteConnectionOptions::Docker(_) => ProjectPickerData::Ssh {
                // Not implemented as a project picker at this time
                connection_string: "".into(),
                nickname: None,
            },
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(options) => ProjectPickerData::Ssh {
                connection_string: format!("mock-{}", options.id).into(),
                nickname: None,
            },
        };
        let _path_task = cx
            .spawn_in(window, {
                let workspace = workspace;
                async move |this, cx| {
                    let Ok(Some(paths)) = rx.await else {
                        workspace
                            .update_in(cx, |workspace, window, cx| {
                                let fs = workspace.project().read(cx).fs().clone();
                                let weak = cx.entity().downgrade();
                                workspace.toggle_modal(window, cx, |window, cx| {
                                    RemoteServerProjects::new(
                                        create_new_window,
                                        fs,
                                        window,
                                        weak,
                                        cx,
                                    )
                                });
                            })
                            .log_err()?;
                        return None;
                    };

                    let app_state = workspace
                        .read_with(cx, |workspace, _| workspace.app_state().clone())
                        .ok()?;

                    let remote_connection = project.read_with(cx, |project, cx| {
                        project.remote_client()?.read(cx).connection()
                    })?;

                    let (paths, paths_with_positions) =
                        determine_paths_with_positions(&remote_connection, paths).await;

                    cx.update(|_, cx| {
                        let fs = app_state.fs.clone();
                        update_settings_file(fs, cx, {
                            let paths = paths
                                .iter()
                                .map(|path| path.to_string_lossy().into_owned())
                                .collect();
                            move |settings, _| match index {
                                ServerIndex::Ssh(index) => {
                                    if let Some(server) = settings
                                        .remote
                                        .ssh_connections
                                        .as_mut()
                                        .and_then(|connections| connections.get_mut(index.0))
                                    {
                                        server.projects.insert(RemoteProject { paths });
                                    };
                                }
                                ServerIndex::Wsl(index) => {
                                    if let Some(server) = settings
                                        .remote
                                        .wsl_connections
                                        .as_mut()
                                        .and_then(|connections| connections.get_mut(index.0))
                                    {
                                        server.projects.insert(RemoteProject { paths });
                                    };
                                }
                            }
                        });
                    })
                    .log_err();

                    let window = if create_new_window {
                        let options = cx
                            .update(|_, cx| (app_state.build_window_options)(None, cx))
                            .log_err()?;
                        let app_state_for_window = app_state.clone();
                        let project_for_window = project.clone();
                        cx.open_window(options, move |window, cx| {
                            let workspace = cx.new(|cx| {
                                telemetry::event!("SSH Project Created");
                                Workspace::new(
                                    None,
                                    project_for_window,
                                    app_state_for_window,
                                    window,
                                    cx,
                                )
                            });
                            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                        })
                        .await
                        .log_err()
                    } else {
                        cx.window_handle().downcast::<MultiWorkspace>()
                    }?;

                    let items = open_remote_project_with_existing_connection(
                        connection, project, paths, app_state, window, None, None, cx,
                    )
                    .await
                    .log_err()
                    .map(|(_workspace, items)| items);

                    if let Some(items) = items {
                        for (item, path) in items.into_iter().zip(paths_with_positions) {
                            let Some(item) = item else {
                                continue;
                            };
                            let Some(row) = path.row else {
                                continue;
                            };
                            if let Some(active_editor) = item.downcast::<Editor>() {
                                window
                                    .update(cx, |_, window, cx| {
                                        active_editor.update(cx, |editor, cx| {
                                            let row = row.saturating_sub(1);
                                            let col = path.column.unwrap_or(0).saturating_sub(1);
                                            let Some(buffer) =
                                                editor.buffer().read(cx).as_singleton()
                                            else {
                                                return;
                                            };
                                            let buffer_snapshot = buffer.read(cx).snapshot();
                                            let point =
                                                buffer_snapshot.point_from_external_input(row, col);
                                            editor.go_to_singleton_buffer_point(point, window, cx);
                                        });
                                    })
                                    .ok();
                            }
                        }
                    }

                    this.update(cx, |_, cx| {
                        cx.emit(DismissEvent);
                    })
                    .ok();
                    Some(())
                }
            })
            .shared();
        cx.new(|_| Self {
            _path_task,
            picker,
            data,
        })
    }
}

impl gpui::Render for ProjectPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .child(match &self.data {
                ProjectPickerData::Ssh {
                    connection_string,
                    nickname,
                } => SshConnectionHeader {
                    connection_string: connection_string.clone(),
                    paths: Default::default(),
                    nickname: nickname.clone(),
                    is_wsl: false,
                    is_devcontainer: false,
                }
                .render(window, cx),
                ProjectPickerData::Wsl { distro_name } => SshConnectionHeader {
                    connection_string: distro_name.clone(),
                    paths: Default::default(),
                    nickname: None,
                    is_wsl: true,
                    is_devcontainer: false,
                }
                .render(window, cx),
            })
            .child(
                div()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.picker.clone()),
            )
    }
}

#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct SshServerIndex(usize);
impl std::fmt::Display for SshServerIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct WslServerIndex(usize);
impl std::fmt::Display for WslServerIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
enum ServerIndex {
    Ssh(SshServerIndex),
    Wsl(WslServerIndex),
}
impl From<SshServerIndex> for ServerIndex {
    fn from(index: SshServerIndex) -> Self {
        Self::Ssh(index)
    }
}
impl From<WslServerIndex> for ServerIndex {
    fn from(index: WslServerIndex) -> Self {
        Self::Wsl(index)
    }
}

#[derive(Clone)]
struct ProjectEntry {
    project: RemoteProject,
}

#[derive(Clone)]
enum RemoteEntry {
    Project {
        projects: Vec<ProjectEntry>,
        connection: Connection,
        index: ServerIndex,
    },
    SshConfig {
        host: SharedString,
    },
}

impl RemoteEntry {
    fn display_host(&self) -> &str {
        match self {
            Self::Project { connection, .. } => match connection {
                Connection::Ssh(c) => c.nickname.as_deref().unwrap_or(&c.host),
                Connection::Wsl(c) => &c.distro_name,
                Connection::DevContainer(c) => &c.name,
            },
            Self::SshConfig { host, .. } => host,
        }
    }

    /// Extra text to match against that isn't shown in the primary label.
    /// When an SSH connection has a nickname, [`display_host`] surfaces the
    /// nickname and the real host is only shown as a muted aux label, so we
    /// index the host here to keep it searchable.
    fn host_alias(&self) -> Option<&str> {
        match self {
            Self::Project {
                connection: Connection::Ssh(c),
                ..
            } if c.nickname.is_some() => Some(&c.host),
            _ => None,
        }
    }

    fn connection(&self) -> Cow<'_, Connection> {
        match self {
            Self::Project { connection, .. } => Cow::Borrowed(connection),
            Self::SshConfig { host, .. } => Cow::Owned(
                SshConnection {
                    host: host.to_string(),
                    ..SshConnection::default()
                }
                .into(),
            ),
        }
    }
}

#[derive(Clone)]
struct DefaultState {
    servers: Vec<RemoteEntry>,
    /// `None` when no filter is active; `Some` carries the fuzzy match results
    /// (server/project indices plus highlight positions) sorted by score.
    filtered_servers: Option<Vec<FilteredServer>>,
    filter_data: Arc<FilterData>,
}

impl DefaultState {
    fn new(ssh_config_servers: &BTreeSet<SharedString>, cx: &mut App) -> Self {
        let ssh_settings = RemoteSettings::get_global(cx);
        let read_ssh_config = ssh_settings.read_ssh_config;

        let ssh_servers = ssh_settings
            .ssh_connections()
            .enumerate()
            .map(|(index, connection)| {
                let projects = connection
                    .projects
                    .iter()
                    .map(|project| ProjectEntry {
                        project: project.clone(),
                    })
                    .collect();
                RemoteEntry::Project {
                    projects,
                    index: ServerIndex::Ssh(SshServerIndex(index)),
                    connection: connection.into(),
                }
            });

        let wsl_servers = ssh_settings
            .wsl_connections()
            .enumerate()
            .map(|(index, connection)| {
                let projects = connection
                    .projects
                    .iter()
                    .map(|project| ProjectEntry {
                        project: project.clone(),
                    })
                    .collect();
                RemoteEntry::Project {
                    projects,
                    index: ServerIndex::Wsl(WslServerIndex(index)),
                    connection: connection.into(),
                }
            });

        let mut servers = ssh_servers.chain(wsl_servers).collect::<Vec<RemoteEntry>>();

        if read_ssh_config {
            let mut extra_servers_from_config = ssh_config_servers.clone();
            for server in &servers {
                if let RemoteEntry::Project {
                    connection: Connection::Ssh(ssh_options),
                    ..
                } = server
                {
                    extra_servers_from_config.remove(&SharedString::new(ssh_options.host.clone()));
                }
            }
            servers.extend(
                extra_servers_from_config
                    .into_iter()
                    .map(|host| RemoteEntry::SshConfig { host }),
            );
        }

        let filter_data = Arc::new(FilterData::build(&servers));
        Self {
            servers,
            filtered_servers: None,
            filter_data,
        }
    }

    fn filter_sync(&mut self, query: &str) {
        if query.is_empty() {
            self.filtered_servers = None;
            return;
        }
        self.filtered_servers = Some(filter::run_sync(&self.filter_data, query));
    }
}

#[derive(Clone)]
enum ViewServerOptionsState {
    Ssh {
        connection: SshConnectionOptions,
        server_index: SshServerIndex,
        entries: [NavigableEntry; 4],
    },
    Wsl {
        connection: WslConnectionOptions,
        server_index: WslServerIndex,
        entries: [NavigableEntry; 2],
    },
}

impl ViewServerOptionsState {
    fn entries(&self) -> &[NavigableEntry] {
        match self {
            Self::Ssh { entries, .. } => entries,
            Self::Wsl { entries, .. } => entries,
        }
    }
}

enum Mode {
    Default,
    ViewServerOptions(ViewServerOptionsState),
    EditNickname(EditNicknameState),
    ProjectPicker(Entity<ProjectPicker>),
    CreateRemoteServer(CreateRemoteServer),
    CreateRemoteDevContainer(CreateRemoteDevContainer),
    #[cfg(target_os = "windows")]
    AddWslDistro(AddWslDistro),
}

impl Mode {
    /// The default mode is backed by [`RemoteServerProjects::default_picker`],
    /// which is rebuilt from settings independently, so this just selects the
    /// variant and ignores its arguments.
    fn default_mode(_ssh_config_servers: &BTreeSet<SharedString>, _cx: &mut App) -> Self {
        Self::Default
    }
}

enum RemoteMatch {
    AddServer,
    AddDevContainer,
    AddWsl,
    Separator,
    ServerHeader {
        server: usize,
        host_positions: Vec<usize>,
    },
    Project {
        server: usize,
        project: usize,
        positions: Vec<usize>,
    },
    OpenFolder {
        server: usize,
    },
    ViewServerOptions {
        server: usize,
    },
}

impl RemoteMatch {
    fn is_selectable(&self) -> bool {
        !matches!(
            self,
            RemoteMatch::Separator | RemoteMatch::ServerHeader { .. }
        )
    }
}

struct RemoteServerPickerDelegate {
    remote_server_projects: WeakEntity<RemoteServerProjects>,
    state: DefaultState,
    matches: Vec<RemoteMatch>,
    selected_index: usize,
    query: String,
    has_open_project: bool,
    supports_dev_containers: bool,
}

impl RemoteServerPickerDelegate {
    fn new(
        remote_server_projects: WeakEntity<RemoteServerProjects>,
        ssh_config_servers: &BTreeSet<SharedString>,
        has_open_project: bool,
        supports_dev_containers: bool,
        cx: &mut App,
    ) -> Self {
        let mut this = Self {
            remote_server_projects,
            state: DefaultState::new(ssh_config_servers, cx),
            matches: Vec::new(),
            selected_index: 0,
            query: String::new(),
            has_open_project,
            supports_dev_containers,
        };
        this.rebuild_matches();
        this
    }

    fn reload(
        &mut self,
        ssh_config_servers: &BTreeSet<SharedString>,
        has_open_project: bool,
        supports_dev_containers: bool,
        cx: &mut App,
    ) {
        self.has_open_project = has_open_project;
        self.supports_dev_containers = supports_dev_containers;
        self.state = DefaultState::new(ssh_config_servers, cx);
        // Settings/ssh-config changes are rare, so re-applying the active query
        // synchronously here is fine; the per-keystroke path filters off-thread.
        self.state.filter_sync(self.query.trim());
        self.rebuild_matches();
    }

    /// Flattens the current (already-filtered) `DefaultState` into the picker's
    /// match list. The fuzzy filtering itself runs separately (off-thread on the
    /// keystroke path, see [`Self::update_matches`]); this only reads
    /// [`DefaultState::filtered_servers`].
    fn rebuild_matches(&mut self) {
        let has_open_project = self.has_open_project;
        let supports_dev_containers = self.supports_dev_containers;

        let mut matches = Vec::new();
        if self.query.trim().is_empty() {
            matches.push(RemoteMatch::AddServer);
            if has_open_project && supports_dev_containers {
                matches.push(RemoteMatch::AddDevContainer);
            }
            if cfg!(target_os = "windows") {
                matches.push(RemoteMatch::AddWsl);
            }
        }

        let push_server = |matches: &mut Vec<RemoteMatch>,
                           server_index: usize,
                           server: &RemoteEntry,
                           host_positions: Vec<usize>,
                           project_matches: Vec<(usize, Vec<usize>)>| {
            if !matches.is_empty() {
                matches.push(RemoteMatch::Separator);
            }
            matches.push(RemoteMatch::ServerHeader {
                server: server_index,
                host_positions,
            });
            match server {
                RemoteEntry::Project { .. } => {
                    for (project, positions) in project_matches {
                        matches.push(RemoteMatch::Project {
                            server: server_index,
                            project,
                            positions,
                        });
                    }
                    matches.push(RemoteMatch::OpenFolder {
                        server: server_index,
                    });
                    matches.push(RemoteMatch::ViewServerOptions {
                        server: server_index,
                    });
                }
                RemoteEntry::SshConfig { .. } => {
                    matches.push(RemoteMatch::OpenFolder {
                        server: server_index,
                    });
                }
            }
        };

        match &self.state.filtered_servers {
            None => {
                for (server_index, server) in self.state.servers.iter().enumerate() {
                    let project_matches = match server {
                        RemoteEntry::Project { projects, .. } => {
                            (0..projects.len()).map(|p| (p, Vec::new())).collect()
                        }
                        RemoteEntry::SshConfig { .. } => Vec::new(),
                    };
                    push_server(
                        &mut matches,
                        server_index,
                        server,
                        Vec::new(),
                        project_matches,
                    );
                }
            }
            Some(results) => {
                for filtered in results {
                    let server_index = filtered.server_index;
                    let Some(server) = self.state.servers.get(server_index) else {
                        continue;
                    };
                    let project_matches = filtered
                        .project_matches
                        .iter()
                        .map(|pm| (pm.project_index, pm.path_positions.clone()))
                        .collect();
                    push_server(
                        &mut matches,
                        server_index,
                        server,
                        filtered.host_positions.clone(),
                        project_matches,
                    );
                }
            }
        }

        self.matches = matches;
        self.selected_index = self
            .matches
            .iter()
            .position(RemoteMatch::is_selectable)
            .unwrap_or(0);
    }

    fn render_server_header(
        &self,
        server_index: usize,
        host_positions: &[usize],
    ) -> Option<AnyElement> {
        let server = self.state.servers.get(server_index)?;
        let connection = server.connection().into_owned();
        let (main_label, aux_label, is_wsl) = match &connection {
            Connection::Ssh(connection) => {
                if let Some(nickname) = connection.nickname.clone() {
                    let aux_label = SharedString::from(format!("({})", connection.host));
                    (nickname, Some(aux_label), false)
                } else {
                    (connection.host.clone(), None, false)
                }
            }
            Connection::Wsl(connection) => (connection.distro_name.clone(), None, true),
            Connection::DevContainer(connection) => (connection.name.clone(), None, false),
        };
        Some(
            h_flex()
                .debug_selector(|| format!("remote-server-{}", server.display_host()))
                .w_full()
                .pt_1()
                .px_3()
                .gap_1()
                .overflow_hidden()
                .child(
                    h_flex()
                        .gap_1()
                        .max_w_96()
                        .overflow_hidden()
                        .text_ellipsis()
                        .when(is_wsl, |this| {
                            this.child(
                                Label::new("WSL:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .child(
                            HighlightedLabel::new(main_label, host_positions.to_vec())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .children(
                    aux_label
                        .map(|label| Label::new(label).size(LabelSize::Small).color(Color::Muted)),
                )
                .into_any_element(),
        )
    }

    fn render_action_item(
        &self,
        ix: usize,
        icon: IconName,
        label: &'static str,
        selected: bool,
    ) -> AnyElement {
        ListItem::new(("remote-action", ix))
            .toggle_state(selected)
            .inset(true)
            .spacing(ui::ListItemSpacing::Sparse)
            .start_slot(Icon::new(icon).color(Color::Muted))
            .child(Label::new(label))
            .into_any_element()
    }
}

impl PickerDelegate for RemoteServerPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "RemoteServerPicker"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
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
        self.matches.get(ix).is_some_and(RemoteMatch::is_selectable)
    }

    fn editor_position(&self) -> PickerEditorPosition {
        PickerEditorPosition::Start
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search remote projects…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some("No matching remote projects.".into())
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.query = query;
        let query = self.query.trim().to_string();

        if query.is_empty() {
            self.state.filtered_servers = None;
            self.rebuild_matches();
            cx.notify();
            return Task::ready(());
        }

        let filter_data = self.state.filter_data.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            // A fresh, never-set cancel flag: stale runs are abandoned when the
            // Picker drops this task on the next keystroke, so out-of-order
            // results can't be applied (mirrors `command_palette`).
            let cancel = AtomicBool::new(false);
            let Some(results) = filter::run_async(&filter_data, &query, &cancel, executor).await
            else {
                return;
            };
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.state.filtered_servers = Some(results);
                    picker.delegate.rebuild_matches();
                    cx.notify();
                })
                .ok();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self.matches.get(self.selected_index) else {
            return;
        };
        let remote_server_projects = self.remote_server_projects.clone();
        match entry {
            RemoteMatch::Separator | RemoteMatch::ServerHeader { .. } => {}
            RemoteMatch::AddServer => {
                remote_server_projects
                    .update(cx, |this, cx| {
                        this.mode = Mode::CreateRemoteServer(CreateRemoteServer::new(window, cx));
                        cx.notify();
                    })
                    .ok();
            }
            RemoteMatch::AddDevContainer => {
                remote_server_projects
                    .update(cx, |this, cx| {
                        this.init_dev_container_mode(window, cx);
                    })
                    .ok();
            }
            RemoteMatch::AddWsl => {
                #[cfg(target_os = "windows")]
                remote_server_projects
                    .update(cx, |this, cx| {
                        this.mode = Mode::AddWslDistro(AddWslDistro::new(window, cx));
                        cx.notify();
                    })
                    .ok();
            }
            RemoteMatch::Project {
                server, project, ..
            } => {
                let Some(RemoteEntry::Project {
                    connection,
                    index,
                    projects,
                    ..
                }) = self.state.servers.get(*server)
                else {
                    return;
                };
                let Some(project_entry) = projects.get(*project) else {
                    return;
                };
                let connection = connection.clone();
                let index = *index;
                let project = project_entry.project.clone();
                remote_server_projects
                    .update(cx, |this, cx| {
                        this.open_remote_project_entry(
                            index, project, connection, secondary, window, cx,
                        );
                    })
                    .ok();
            }
            RemoteMatch::OpenFolder { server } => {
                let Some(server_entry) = self.state.servers.get(*server) else {
                    return;
                };
                cx.emit(DismissEvent);
                match server_entry {
                    RemoteEntry::Project {
                        connection, index, ..
                    } => {
                        let connection = connection.clone();
                        let index = *index;
                        remote_server_projects
                            .update(cx, |this, cx| {
                                this.create_remote_project(index, connection.into(), window, cx);
                            })
                            .ok();
                    }
                    RemoteEntry::SshConfig { host, .. } => {
                        let host = host.clone();
                        let connection = server_entry.connection().into_owned();
                        remote_server_projects
                            .update(cx, |this, cx| {
                                let new_ix = this.create_host_from_ssh_config(&host, cx);
                                this.create_remote_project(
                                    new_ix.into(),
                                    connection.into(),
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    }
                }
            }
            RemoteMatch::ViewServerOptions { server } => {
                let Some(RemoteEntry::Project {
                    connection, index, ..
                }) = self.state.servers.get(*server)
                else {
                    return;
                };
                let connection = connection.clone();
                let index = *index;
                remote_server_projects
                    .update(cx, |this, cx| {
                        this.view_server_options((index, connection.into()), window, cx);
                    })
                    .ok();
            }
        }
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.matches.get(ix)?;
        match entry {
            RemoteMatch::Separator => Some(div().child(ListSeparator).into_any_element()),
            RemoteMatch::ServerHeader {
                server,
                host_positions,
            } => self.render_server_header(*server, host_positions),
            RemoteMatch::AddServer => {
                Some(self.render_action_item(ix, IconName::Plus, "Connect SSH Server", selected))
            }
            RemoteMatch::AddDevContainer => {
                Some(self.render_action_item(ix, IconName::Plus, "Connect Dev Container", selected))
            }
            RemoteMatch::AddWsl => {
                Some(self.render_action_item(ix, IconName::Plus, "Add WSL Distro", selected))
            }
            RemoteMatch::OpenFolder { .. } => {
                Some(self.render_action_item(ix, IconName::Plus, "Open Folder", selected))
            }
            RemoteMatch::ViewServerOptions { .. } => Some(self.render_action_item(
                ix,
                IconName::Settings,
                "View Server Options",
                selected,
            )),
            RemoteMatch::Project {
                server,
                project,
                positions,
            } => {
                let server_entry = self.state.servers.get(*server)?;
                let RemoteEntry::Project {
                    projects, index, ..
                } = server_entry
                else {
                    return None;
                };
                let project_entry = projects.get(*project)?;
                let server_ix = *index;
                let remote_project = project_entry.project.clone();
                let paths = remote_project.paths.clone();
                let remote_server_projects = self.remote_server_projects.clone();

                Some(
                    ListItem::new(("remote-project", ix))
                        .toggle_state(selected)
                        .inset(true)
                        .spacing(ui::ListItemSpacing::Sparse)
                        .start_slot(
                            Icon::new(IconName::Folder)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .child(
                            HighlightedLabel::new(paths.join(", "), positions.clone())
                                .truncate_start(),
                        )
                        .tooltip(Tooltip::text(paths.join("\n")))
                        .end_slot(
                            div().mr_2().child(
                                IconButton::new("remove-remote-project", IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .shape(IconButtonShape::Square)
                                    .size(ButtonSize::Large)
                                    .tooltip(Tooltip::text("Delete Remote Project"))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        let remote_project = remote_project.clone();
                                        remote_server_projects
                                            .update(cx, |this, cx| {
                                                this.delete_remote_project(
                                                    server_ix,
                                                    &remote_project,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                    })),
                            ),
                        )
                        .show_end_slot_on_hover()
                        .into_any_element(),
                )
            }
        }
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let is_project_selected = matches!(
            self.matches.get(self.selected_index),
            Some(RemoteMatch::Project { .. })
        );

        let confirm_button = |label: SharedString| {
            Button::new("select", label)
                .key_binding(KeyBinding::for_action(&menu::Confirm, cx))
                .on_click(|_, window, cx| window.dispatch_action(menu::Confirm.boxed_clone(), cx))
        };

        let buttons = if is_project_selected {
            h_flex()
                .gap_1()
                .child(
                    Button::new("open_new_window", "New Window")
                        .key_binding(KeyBinding::for_action(&menu::SecondaryConfirm, cx))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        }),
                )
                .child(confirm_button("Open".into()))
                .into_any_element()
        } else {
            confirm_button("Select".into()).into_any_element()
        };

        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(buttons)
                .into_any(),
        )
    }
}

impl RemoteServerProjects {
    #[cfg(target_os = "windows")]
    pub fn wsl(
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            Mode::AddWslDistro(AddWslDistro::new(window, cx)),
            create_new_window,
            fs,
            window,
            workspace,
            cx,
        )
    }

    pub fn new(
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            Mode::default_mode(&BTreeSet::new(), cx),
            create_new_window,
            fs,
            window,
            workspace,
            cx,
        )
    }

    /// Creates a new RemoteServerProjects modal that opens directly in dev container creation mode.
    /// Used when suggesting dev container connection from toast notification.
    pub fn new_dev_container(
        fs: Arc<dyn Fs>,
        configs: Vec<DevContainerConfig>,
        app_state: Arc<AppState>,
        dev_container_context: Option<DevContainerContext>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_mode = if configs.len() > 1 {
            DevContainerCreationProgress::SelectingConfig
        } else {
            DevContainerCreationProgress::Creating
        };

        let mut this = Self::new_inner(
            Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(initial_mode, cx)),
            false,
            fs,
            window,
            workspace,
            cx,
        );

        if let Some(context) = &dev_container_context {
            this.dev_container_build_mode = context.build_mode;
        }

        if configs.len() > 1 {
            let delegate = DevContainerPickerDelegate::new(configs, cx.weak_entity());
            this.dev_container_picker =
                Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));
        } else if let Some(context) = dev_container_context {
            let config = configs.into_iter().next();
            this.open_dev_container(config, app_state, context, window, cx);
            this.view_in_progress_dev_container(window, cx);
        } else {
            this.view_dev_container_without_project_directory(window, cx);
        }

        this
    }

    pub fn popover(
        fs: Arc<dyn Fs>,
        workspace: WeakEntity<Workspace>,
        create_new_window: Option<bool>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let create_new_window =
            create_new_window.unwrap_or_else(|| crate::default_open_in_new_window(cx));
        cx.new(|cx| {
            let server = Self::new(create_new_window, fs, window, workspace, cx);
            server.focus_handle(cx).focus(window, cx);
            server
        })
    }

    fn new_inner(
        mode: Mode,
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let remote_server_projects = cx.weak_entity();
        // The modal is constructed inside a `workspace.update`, so the workspace
        // entity can't be read here; start with conservative defaults and refresh
        // the real flags via `defer_in` once construction completes.
        let default_picker = cx.new(|cx| {
            let delegate = RemoteServerPickerDelegate::new(
                remote_server_projects,
                &BTreeSet::new(),
                false,
                true,
                cx,
            );
            Picker::list(delegate, window, cx)
                .list_measure_all()
                .show_scrollbar(true)
                .embedded()
        });
        let mut read_ssh_config = RemoteSettings::get_global(cx).read_ssh_config;
        let ssh_config_updates = if read_ssh_config {
            spawn_ssh_config_watch(fs.clone(), window, cx)
        } else {
            Task::ready(())
        };

        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |recent_projects, window, cx| {
                let new_read_ssh_config = RemoteSettings::get_global(cx).read_ssh_config;
                if read_ssh_config != new_read_ssh_config {
                    read_ssh_config = new_read_ssh_config;
                    if read_ssh_config {
                        recent_projects.ssh_config_updates =
                            spawn_ssh_config_watch(fs.clone(), window, cx);
                    } else {
                        recent_projects.ssh_config_servers.clear();
                        recent_projects.ssh_config_updates = Task::ready(());
                    }
                }
                recent_projects.refresh_default_picker(window, cx);
            });

        let dismiss_subscription = cx.subscribe(&default_picker, |_, _, _, cx| {
            cx.emit(DismissEvent);
        });

        cx.defer_in(window, |this, window, cx| {
            this.refresh_default_picker(window, cx);
        });

        Self {
            mode,
            focus_handle,
            default_picker,
            workspace,
            retained_connections: Vec::new(),
            ssh_config_updates,
            ssh_config_servers: BTreeSet::new(),
            create_new_window,
            dev_container_picker: None,
            dev_container_build_mode: DevContainerBuildMode::default(),
            last_dev_container_config: None,
            _subscriptions: vec![settings_subscription, dismiss_subscription],
            allow_dismissal: true,
            creates_dev_container_in_background: false,
        }
    }

    fn project_picker(
        create_new_window: bool,
        index: ServerIndex,
        connection_options: remote::RemoteConnectionOptions,
        project: Entity<Project>,
        home_dir: RemotePathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        let fs = project.read(cx).fs().clone();
        let mut this = Self::new(create_new_window, fs, window, workspace.clone(), cx);
        this.mode = Mode::ProjectPicker(ProjectPicker::new(
            create_new_window,
            index,
            connection_options,
            project,
            home_dir,
            workspace,
            window,
            cx,
        ));
        cx.notify();

        this
    }

    fn create_ssh_server(
        &mut self,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = get_text(&editor, cx);
        if input.is_empty() {
            return;
        }

        let connection_options = match SshConnectionOptions::parse_command_line(&input) {
            Ok(c) => c,
            Err(e) => {
                self.mode = Mode::CreateRemoteServer(CreateRemoteServer {
                    address_editor: editor,
                    address_error: Some(format!("could not parse: {:?}", e).into()),
                    ssh_prompt: None,
                    _creating: None,
                });
                return;
            }
        };
        let ssh_prompt = cx.new(|cx| {
            RemoteConnectionPrompt::new(
                connection_options.connection_string(),
                connection_options.nickname.clone(),
                false,
                false,
                window,
                cx,
            )
        });

        let connection = connect(
            ConnectionIdentifier::setup(),
            RemoteConnectionOptions::Ssh(connection_options.clone()),
            ssh_prompt.clone(),
            window,
            cx,
        )
        .prompt_err("Failed to connect", window, cx, |_, _, _| None);

        let address_editor = editor.clone();
        let creating = cx.spawn_in(window, async move |this, cx| {
            match connection.await {
                Some(Some(client)) => this
                    .update_in(cx, |this, window, cx| {
                        info!("ssh server created");
                        telemetry::event!("SSH Server Created");
                        this.retained_connections.push(client);
                        this.add_ssh_server(connection_options, cx);
                        this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                        this.focus_handle(cx).focus(window, cx);
                        cx.notify()
                    })
                    .log_err(),
                _ => this
                    .update(cx, |this, cx| {
                        address_editor.update(cx, |this, _| {
                            this.set_read_only(false);
                        });
                        this.mode = Mode::CreateRemoteServer(CreateRemoteServer {
                            address_editor,
                            address_error: None,
                            ssh_prompt: None,
                            _creating: None,
                        });
                        cx.notify()
                    })
                    .log_err(),
            };
            None
        });

        editor.update(cx, |this, _| {
            this.set_read_only(true);
        });
        self.mode = Mode::CreateRemoteServer(CreateRemoteServer {
            address_editor: editor,
            address_error: None,
            ssh_prompt: Some(ssh_prompt),
            _creating: Some(creating),
        });
    }

    #[cfg(target_os = "windows")]
    fn connect_wsl_distro(
        &mut self,
        picker: Entity<Picker<crate::wsl_picker::WslPickerDelegate>>,
        distro: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection_options = WslConnectionOptions {
            distro_name: distro,
            user: None,
        };

        let prompt = cx.new(|cx| {
            RemoteConnectionPrompt::new(
                connection_options.distro_name.clone(),
                None,
                true,
                false,
                window,
                cx,
            )
        });
        let connection = connect(
            ConnectionIdentifier::setup(),
            connection_options.clone().into(),
            prompt.clone(),
            window,
            cx,
        )
        .prompt_err("Failed to connect", window, cx, |_, _, _| None);

        let wsl_picker = picker.clone();
        let creating = cx.spawn_in(window, async move |this, cx| {
            match connection.await {
                Some(Some(client)) => this.update_in(cx, |this, window, cx| {
                    telemetry::event!("WSL Distro Added");
                    this.retained_connections.push(client);
                    let Some(fs) = this
                        .workspace
                        .read_with(cx, |workspace, cx| {
                            workspace.project().read(cx).fs().clone()
                        })
                        .log_err()
                    else {
                        return;
                    };

                    crate::add_wsl_distro(fs, &connection_options, cx);
                    this.mode = Mode::default_mode(&BTreeSet::new(), cx);
                    this.focus_handle(cx).focus(window, cx);
                    cx.notify();
                }),
                _ => this.update(cx, |this, cx| {
                    this.mode = Mode::AddWslDistro(AddWslDistro {
                        picker: wsl_picker,
                        connection_prompt: None,
                        _creating: None,
                    });
                    cx.notify();
                }),
            }
            .log_err();
        });

        self.mode = Mode::AddWslDistro(AddWslDistro {
            picker,
            connection_prompt: Some(prompt),
            _creating: Some(creating),
        });
    }

    fn view_server_options(
        &mut self,
        (server_index, connection): (ServerIndex, RemoteConnectionOptions),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = Mode::ViewServerOptions(match (server_index, connection) {
            (ServerIndex::Ssh(server_index), RemoteConnectionOptions::Ssh(connection)) => {
                ViewServerOptionsState::Ssh {
                    connection,
                    server_index,
                    entries: std::array::from_fn(|_| NavigableEntry::focusable(cx)),
                }
            }
            (ServerIndex::Wsl(server_index), RemoteConnectionOptions::Wsl(connection)) => {
                ViewServerOptionsState::Wsl {
                    connection,
                    server_index,
                    entries: std::array::from_fn(|_| NavigableEntry::focusable(cx)),
                }
            }
            _ => {
                log::error!("server index and connection options mismatch");
                self.mode = Mode::default_mode(&BTreeSet::default(), cx);
                return;
            }
        });
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Without a project directory, there is nothing to open in a container,
    /// so the modal says so instead of showing a creation that never starts.
    fn view_dev_container_without_project_directory(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::error!("No active project directory for Dev Container");
        self.allow_dismissal = true;
        self.mode = Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(
            DevContainerCreationProgress::Error(
                "Open a folder first, then open it in a dev container.".to_string(),
            ),
            cx,
        ));
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn view_in_progress_dev_container(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.allow_dismissal = false;
        self.mode = Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(
            DevContainerCreationProgress::Creating,
            cx,
        ));
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn create_remote_project(
        &mut self,
        index: ServerIndex,
        connection_options: RemoteConnectionOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let create_new_window = self.create_new_window;
        workspace.update(cx, |_, cx| {
            cx.defer_in(window, move |workspace, window, cx| {
                let app_state = workspace.app_state().clone();
                workspace.toggle_modal(window, cx, |window, cx| {
                    RemoteConnectionModal::new(&connection_options, Vec::new(), window, cx)
                });
                // can be None if another copy of this modal opened in the meantime
                let Some(modal) = workspace.active_modal::<RemoteConnectionModal>(cx) else {
                    return;
                };
                let prompt = modal.read(cx).prompt.clone();

                let connect = connect(
                    ConnectionIdentifier::setup(),
                    connection_options.clone(),
                    prompt,
                    window,
                    cx,
                )
                .prompt_err("Failed to connect", window, cx, |_, _, _| None);

                cx.spawn_in(window, async move |workspace, cx| {
                    let session = connect.await;

                    workspace.update(cx, |workspace, cx| {
                        if let Some(prompt) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                            prompt.update(cx, |prompt, cx| prompt.finished(cx))
                        }
                    })?;

                    let Some(Some(session)) = session else {
                        return workspace.update_in(cx, |workspace, window, cx| {
                            let weak = cx.entity().downgrade();
                            let fs = workspace.project().read(cx).fs().clone();
                            workspace.toggle_modal(window, cx, |window, cx| {
                                RemoteServerProjects::new(create_new_window, fs, window, weak, cx)
                            });
                        });
                    };

                    let (path_style, project) = cx.update(|_, cx| {
                        (
                            session.read(cx).path_style(),
                            project::Project::remote(
                                session,
                                app_state.client.clone(),
                                app_state.managed_resources.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                true,
                                cx,
                            ),
                        )
                    })?;

                    let home_dir = project
                        .read_with(cx, |project, cx| project.resolve_abs_path("~", cx))
                        .await
                        .and_then(|path| path.into_abs_path())
                        .map(|path| RemotePathBuf::new(path, path_style))
                        .unwrap_or_else(|| match path_style {
                            PathStyle::Unix => RemotePathBuf::from_str("/", PathStyle::Unix),
                            PathStyle::Windows => {
                                RemotePathBuf::from_str("C:\\", PathStyle::Windows)
                            }
                        });

                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            let weak = cx.entity().downgrade();
                            workspace.toggle_modal(window, cx, |window, cx| {
                                RemoteServerProjects::project_picker(
                                    create_new_window,
                                    index,
                                    connection_options,
                                    project,
                                    home_dir,
                                    window,
                                    cx,
                                    weak,
                                )
                            });
                        })
                        .ok();
                    Ok(())
                })
                .detach();
            })
        })
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match &self.mode {
            Mode::Default | Mode::ViewServerOptions(_) => {}
            Mode::ProjectPicker(_) => {}
            Mode::CreateRemoteServer(state) => {
                if let Some(prompt) = state.ssh_prompt.as_ref() {
                    prompt.update(cx, |prompt, cx| {
                        prompt.confirm(window, cx);
                    });
                    return;
                }

                self.create_ssh_server(state.address_editor.clone(), window, cx);
            }
            Mode::CreateRemoteDevContainer(_) => {}
            Mode::EditNickname(state) => {
                let text = Some(state.editor.read(cx).text(cx)).filter(|text| !text.is_empty());
                let index = state.index;
                self.update_settings_file(cx, move |setting, _| {
                    if let Some(connections) = setting.ssh_connections.as_mut()
                        && let Some(connection) = connections.get_mut(index.0)
                    {
                        connection.nickname = text;
                    }
                });
                self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
                self.focus_handle.focus(window, cx);
            }
            #[cfg(target_os = "windows")]
            Mode::AddWslDistro(state) => {
                let delegate = &state.picker.read(cx).delegate;
                let distro = delegate.selected_distro().unwrap();
                self.connect_wsl_distro(state.picker.clone(), distro, window, cx);
            }
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        match &self.mode {
            Mode::Default => {
                cx.emit(DismissEvent);
            }
            Mode::CreateRemoteServer(state) if state.ssh_prompt.is_some() => {
                let new_state = CreateRemoteServer::new(window, cx);
                let old_prompt = state.address_editor.read(cx).text(cx);
                new_state.address_editor.update(cx, |this, cx| {
                    this.set_text(old_prompt, window, cx);
                });

                self.mode = Mode::CreateRemoteServer(new_state);
                cx.notify();
            }
            Mode::CreateRemoteDevContainer(CreateRemoteDevContainer {
                progress:
                    DevContainerCreationProgress::Error(_) | DevContainerCreationProgress::Creating,
                ..
            }) => {
                cx.emit(DismissEvent);
            }
            _ => {
                self.allow_dismissal = true;
                self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
                self.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        }
    }

    /// Rebuilds the default picker's data from the latest settings/ssh-config
    /// and re-applies the current filter query.
    fn workspace_flags(workspace: &WeakEntity<Workspace>, cx: &App) -> (bool, bool) {
        let has_open_project = workspace
            .upgrade()
            .map(|workspace| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .is_some()
            })
            .unwrap_or(false);
        let supports_dev_containers = workspace
            .upgrade()
            .map(|workspace| {
                dev_container::supports_dev_containers(workspace.read(cx).project().read(cx), cx)
            })
            .unwrap_or(true);
        (has_open_project, supports_dev_containers)
    }

    fn refresh_default_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ssh_config_servers = self.ssh_config_servers.clone();
        let (has_open_project, supports_dev_containers) =
            Self::workspace_flags(&self.workspace, cx);
        self.default_picker.update(cx, |picker, cx| {
            picker.delegate.reload(
                &ssh_config_servers,
                has_open_project,
                supports_dev_containers,
                cx,
            );
            picker.refresh(window, cx);
        });
    }

    /// Opens a saved remote project, mirroring whether a new window should be
    /// created based on the modal's `create_new_window` preference and whether
    /// the confirm was a secondary (platform-modifier) confirm.
    fn open_remote_project_entry(
        &mut self,
        _index: ServerIndex,
        project: RemoteProject,
        connection: Connection,
        secondary_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(app_state) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().clone())
            .log_err()
        else {
            return;
        };
        let create_new_window = self.create_new_window;
        cx.emit(DismissEvent);

        let replace_window = match (create_new_window, secondary_confirm) {
            (true, false) | (false, true) => None,
            (true, true) | (false, false) => window.window_handle().downcast::<MultiWorkspace>(),
        };

        cx.spawn_in(window, async move |_, cx| {
            let result = open_remote_project(
                connection.into(),
                project.paths.into_iter().map(PathBuf::from).collect(),
                app_state,
                OpenOptions {
                    requesting_window: replace_window,
                    ..OpenOptions::default()
                },
                cx,
            )
            .await;
            if let Err(e) = result {
                log::error!("Failed to connect: {e:#}");
                cx.prompt(
                    gpui::PromptLevel::Critical,
                    "Failed to connect",
                    Some(&e.to_string()),
                    &["OK"],
                )
                .await
                .ok();
            }
        })
        .detach();
    }

    fn update_settings_file(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut RemoteSettingsContent, &App) + Send + Sync + 'static,
    ) {
        let Some(fs) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().fs.clone())
            .log_err()
        else {
            return;
        };
        update_settings_file(fs, cx, move |setting, cx| f(&mut setting.remote, cx));
    }

    fn delete_ssh_server(&mut self, server: SshServerIndex, cx: &mut Context<Self>) {
        self.update_settings_file(cx, move |setting, _| {
            if let Some(connections) = setting.ssh_connections.as_mut()
                && connections.get(server.0).is_some()
            {
                connections.remove(server.0);
            }
        });
    }

    fn delete_remote_project(
        &mut self,
        server: ServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        match server {
            ServerIndex::Ssh(server) => {
                self.delete_ssh_project(server, project, cx);
            }
            ServerIndex::Wsl(server) => {
                self.delete_wsl_project(server, project, cx);
            }
        }
    }

    fn delete_ssh_project(
        &mut self,
        server: SshServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        let project = project.clone();
        self.update_settings_file(cx, move |setting, _| {
            if let Some(server) = setting
                .ssh_connections
                .as_mut()
                .and_then(|connections| connections.get_mut(server.0))
            {
                server.projects.remove(&project);
            }
        });
    }

    fn delete_wsl_project(
        &mut self,
        server: WslServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        let project = project.clone();
        self.update_settings_file(cx, move |setting, _| {
            if let Some(server) = setting
                .wsl_connections
                .as_mut()
                .and_then(|connections| connections.get_mut(server.0))
            {
                server.projects.remove(&project);
            }
        });
    }

    fn delete_wsl_distro(&mut self, server: WslServerIndex, cx: &mut Context<Self>) {
        self.update_settings_file(cx, move |setting, _| {
            if let Some(connections) = setting.wsl_connections.as_mut() {
                connections.remove(server.0);
            }
        });
    }

    fn add_ssh_server(
        &mut self,
        connection_options: remote::SshConnectionOptions,
        cx: &mut Context<Self>,
    ) {
        self.update_settings_file(cx, move |setting, _| {
            setting
                .ssh_connections
                .get_or_insert(Default::default())
                .push(SshConnection {
                    host: connection_options.host.to_string(),
                    username: connection_options.username,
                    port: connection_options.port,
                    projects: BTreeSet::new(),
                    nickname: None,
                    args: connection_options.args.unwrap_or_default(),
                    upload_binary_over_ssh: None,
                    port_forwards: connection_options.port_forwards,
                    connection_timeout: connection_options.connection_timeout,
                })
        });
    }

    fn edit_in_dev_container_json(
        &mut self,
        config: Option<DevContainerConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            cx.notify();
            return;
        };

        let config_path = config
            .map(|c| c.config_path)
            .unwrap_or_else(|| PathBuf::from(".devcontainer/devcontainer.json"));

        // A configuration kept outside of the project, for its repository.
        if config_path.is_absolute() {
            workspace.update(cx, |workspace, cx| {
                workspace
                    .open_abs_path(config_path, OpenOptions::default(), window, cx)
                    .detach_and_log_err(cx);
            });
            cx.emit(DismissEvent);
            cx.notify();
            return;
        }

        workspace.update(cx, |workspace, cx| {
            let project = workspace.project().clone();

            let worktree = project
                .read(cx)
                .visible_worktrees(cx)
                .find_map(|tree| tree.read(cx).root_entry()?.is_dir().then_some(tree));

            if let Some(worktree) = worktree {
                let tree_id = worktree.read(cx).id();
                let devcontainer_path =
                    match RelPath::new(&config_path, util::paths::PathStyle::Unix) {
                        Ok(path) => path.into_owned(),
                        Err(error) => {
                            log::error!(
                                "Invalid devcontainer path: {} - {}",
                                config_path.display(),
                                error
                            );
                            return;
                        }
                    };
                cx.spawn_in(window, async move |workspace, cx| {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_path(
                                (tree_id, devcontainer_path),
                                None,
                                true,
                                window,
                                cx,
                            )
                        })?
                        .await
                })
                .detach();
            } else {
                return;
            }
        });
        cx.emit(DismissEvent);
        cx.notify();
    }

    fn init_dev_container_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_trusted = self
            .workspace
            .update(cx, |workspace, cx| {
                project_is_trusted(workspace.project(), cx)
            })
            .unwrap_or(true);
        if !is_trusted {
            // Opening a dev container asks to trust the project first.
            cx.emit(DismissEvent);
            window.dispatch_action(Box::new(OpenDevContainer), cx);
            return;
        }

        let configs = self
            .workspace
            .read_with(cx, |workspace, cx| {
                dev_container_configs(workspace.project(), cx)
            })
            .unwrap_or_else(|_| Task::ready(Vec::new()));
        cx.spawn_in(window, async move |this, cx| {
            let configs = configs.await;
            this.update_in(cx, |this, window, cx| {
                this.open_dev_container_with_configs(configs, window, cx)
            })
            .log_err();
        })
        .detach();
    }

    fn open_dev_container_with_configs(
        &mut self,
        configs: Vec<DevContainerConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if configs.len() > 1 {
            let delegate = DevContainerPickerDelegate::new(configs, cx.weak_entity());
            self.dev_container_picker =
                Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));

            let state =
                CreateRemoteDevContainer::new(DevContainerCreationProgress::SelectingConfig, cx);
            self.mode = Mode::CreateRemoteDevContainer(state);
            cx.notify();
        } else {
            self.create_dev_container_of_project(configs.into_iter().next(), window, cx);
        }
    }

    /// Creates the dev container of the project of the workspace from
    /// `config`, in the build mode of this modal.
    fn create_dev_container_of_project(
        &mut self,
        config: Option<DevContainerConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app_state_and_context = self
            .workspace
            .read_with(cx, |workspace, cx| {
                let app_state = workspace.app_state().clone();
                let context = DevContainerContext::from_project(workspace.project().read(cx), cx)?;
                Some((app_state, context))
            })
            .ok()
            .flatten();
        if let Some((app_state, mut context)) = app_state_and_context {
            context.build_mode = self.dev_container_build_mode;
            self.open_dev_container(config, app_state, context, window, cx);
            self.view_in_progress_dev_container(window, cx);
        } else {
            self.view_dev_container_without_project_directory(window, cx);
        }
    }

    fn open_dev_container(
        &mut self,
        config: Option<DevContainerConfig>,
        app_state: Arc<AppState>,
        mut context: DevContainerContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_dev_container_config = config.clone();
        let replace_window = window.window_handle().downcast::<MultiWorkspace>();
        let app_state = Arc::downgrade(&app_state);

        let log_header = match &context.host {
            None => format!(
                "Creating the dev container of {}",
                context.project_directory.display()
            ),
            Some(host) => format!(
                "Creating the dev container of {} on {}",
                context.project_directory.display(),
                host.options.connection_options().display_name()
            ),
        };
        let creation_log = dev_container::CreationLog::start(&log_header, None);
        let mut late_events = creation_log.late_events();
        context.creation_log = creation_log.clone();

        // The lifecycle commands run on a container whose engine is on this
        // machine; for one on a remote host, that host runs them.
        let lifecycle_connections = Rc::new(RefCell::new(Vec::new()));
        let _serve_lifecycle_credentials = if context.host.is_none() {
            let (requests_tx, requests_rx) = mpsc::unbounded();
            context.lifecycle_credentials = Some(Arc::new(ConnectionCredentials {
                requests: requests_tx,
            }));
            let connections = lifecycle_connections.clone();
            Some(cx.spawn(async move |_, cx| {
                serve_lifecycle_credentials(requests_rx, connections, cx).await
            }))
        } else {
            None
        };

        let workspace = self.workspace.clone();
        // A creation that is still running for the workspace loses its
        // sender, which cancels it as well.
        let (cancel_tx, cancel_rx) = oneshot::channel();
        cx.default_global::<DevContainerCreations>()
            .0
            .insert(workspace.entity_id(), cancel_tx);
        cx.spawn_in(window, async move |entity, cx| {
            // Kept until the project is opened, so that it reuses the connection
            // the lifecycle commands got the credentials through.
            let _lifecycle_connections = lifecycle_connections;
            let _serve_lifecycle_credentials = _serve_lifecycle_credentials;
            let environment = context.environment(cx).await;
            let host = context.host.as_ref().map(|host| host.options.clone());
            // The window of the container replaces this one, whose project
            // shuts its remote server down, while that of the host has to go
            // on with the commands that follow `waitFor`.
            let mut host_client = match &mut context.host {
                Some(host) => connect_to_host_of_creation(host, cx).await,
                None => None,
            };

            let creation = {
                let start = start_dev_container_with_config(context, config, environment).fuse();
                futures::pin_mut!(start);
                // Abandoning the creation stops the command it is running.
                futures::select_biased! {
                    _ = cancel_rx.fuse() => None,
                    creation = start => Some(creation),
                }
            };
            if creation.is_none() {
                creation_log.write("\nThe creation was cancelled.\n".as_bytes());
            }
            creation_log.finish();
            if !matches!(creation, Some(Ok(_))) {
                shut_down_host_of_creation(host_client.take(), cx).await;
            }
            workspace
                .update(cx, |workspace, cx| {
                    workspace.dismiss_notification(&dev_container_creation_notification_id(), cx);
                })
                .ok();
            let Some(creation) = creation else {
                entity
                    .update(cx, |this, cx| {
                        this.allow_dismissal = true;
                        cx.emit(DismissEvent);
                    })
                    .ok();
                return;
            };
            cx.update(|_, cx| {
                cx.default_global::<DevContainerCreations>()
                    .0
                    .remove(&workspace.entity_id());
            })
            .log_err();
            let (dev_container_connection, starting_dir) = match creation {
                Ok((c, s)) => (c, s),
                Err(e) => {
                    log::error!("Failed to start dev container: {:?}", e);
                    let in_background = entity
                        .read_with(cx, |this, _| this.creates_dev_container_in_background)
                        .unwrap_or(true);
                    // Without the modal, which shows the error, the prompt is
                    // what leads to the log and to another attempt.
                    if in_background {
                        let answer = cx
                            .prompt(
                                gpui::PromptLevel::Critical,
                                "Failed to create the dev container",
                                Some(&format!("{e}")),
                                &["Retry", "Show Log", "Close"],
                            )
                            .await;
                        cx.update(|window, cx| match answer {
                            Ok(0) => window.dispatch_action(Box::new(OpenDevContainer), cx),
                            Ok(1) => window.dispatch_action(Box::new(ShowDevContainerLog), cx),
                            _ => {}
                        })
                        .log_err();
                        return;
                    }
                    entity
                        .update_in(cx, |remote_server_projects, window, cx| {
                            remote_server_projects.allow_dismissal = true;
                            remote_server_projects.mode =
                                Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(
                                    DevContainerCreationProgress::Error(format!("{e}")),
                                    cx,
                                ));
                            remote_server_projects.focus_handle(cx).focus(window, cx);
                        })
                        .ok();
                    return;
                }
            };
            cx.update(|_, cx| {
                ExtensionStore::global(cx).update(cx, |this, cx| {
                    for extension in &dev_container_connection.extension_ids {
                        log::info!("Installing extension {extension} from devcontainer");
                        this.install_latest_extension(Arc::from(extension.clone()), cx);
                    }
                })
            })
            .log_err();

            // The modal is gone already when it was dismissed while creating.
            entity
                .update(cx, |this, cx| {
                    this.allow_dismissal = true;
                    cx.emit(DismissEvent);
                })
                .ok();

            let Some(app_state) = app_state.upgrade() else {
                shut_down_host_of_creation(host_client.take(), cx).await;
                return;
            };
            let result = open_remote_project(
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: dev_container_connection.name,
                    remote_user: dev_container_connection.remote_user,
                    container_id: dev_container_connection.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: dev_container_connection.use_podman,
                    engine: dev_container_connection.engine,
                    remote_env: dev_container_connection.remote_env,
                    host,
                }),
                vec![PathBuf::from(&starting_dir)],
                app_state,
                OpenOptions {
                    requesting_window: replace_window,
                    ..OpenOptions::default()
                },
                cx,
            )
            .await;
            // The project was trusted to create the container, and the
            // container holds that project.
            if let Ok(window) = &result {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        let workspace = multi_workspace.workspace().clone();
                        let project = workspace.read(cx).project().clone();
                        trust_project_directory(&project, PathBuf::from(&starting_dir), cx);

                        // The commands that follow `waitFor` run while the
                        // project is open, where nothing else shows that one
                        // of them failed.
                        let container_workspace = workspace.downgrade();
                        let host_client = host_client.take();
                        cx.spawn(async move |_, cx| {
                            while let Some(late_event) = late_events.next().await {
                                if let LateEvent::Failure(failure) = late_event {
                                    show_dev_container_late_failure(
                                        &container_workspace,
                                        failure,
                                        cx,
                                    );
                                }
                            }
                            shut_down_host_of_creation(host_client, cx).await;
                        })
                        .detach();

                        let replaced =
                            replaced_dev_container_workspaces(multi_workspace, &workspace, cx);
                        if !replaced.is_empty() {
                            multi_workspace
                                .remove(replaced, RemovalIntent::CloseProject, window, cx)
                                .detach_and_log_err(cx);
                        }
                    })
                    .log_err();
            }
            // Still there when no window follows the commands after `waitFor`.
            shut_down_host_of_creation(host_client.take(), cx).await;
            if let Err(e) = result {
                log::error!("Failed to connect: {e:#}");
                cx.prompt(
                    gpui::PromptLevel::Critical,
                    "Failed to connect",
                    Some(&e.to_string()),
                    &["OK"],
                )
                .await
                .ok();
            }
        })
        .detach();
    }

    fn render_dev_container_error_action(
        &self,
        id: &'static str,
        entry: &NavigableEntry,
        icon: IconName,
        label: &'static str,
        on_confirm: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on_click = on_confirm.clone();
        div()
            .id(id)
            .track_focus(&entry.focus_handle)
            .on_action(
                cx.listener(move |this, _: &menu::Confirm, window, cx| {
                    on_confirm(this, window, cx)
                }),
            )
            .child(
                ListItem::new(SharedString::from(format!("li-{id}")))
                    .toggle_state(entry.focus_handle.contains_focused(window, cx))
                    .inset(true)
                    .spacing(ui::ListItemSpacing::Sparse)
                    .start_slot(Icon::new(icon).color(Color::Muted).size(IconSize::Small))
                    .child(Label::new(label))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx))),
            )
    }

    fn render_create_dev_container(
        &self,
        state: &CreateRemoteDevContainer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match &state.progress {
            DevContainerCreationProgress::Error(message) => {
                let can_edit_configuration = self.last_dev_container_config.is_some();
                let mut view = Navigable::new(
                    div()
                        .child(
                            div().track_focus(&self.focus_handle(cx)).size_full().child(
                                v_flex()
                                    .py_1()
                                    .child(
                                        ListItem::new("Error")
                                            .inset(true)
                                            .selectable(false)
                                            .spacing(ui::ListItemSpacing::Sparse)
                                            .start_slot(
                                                Icon::new(IconName::XCircle).color(Color::Error),
                                            )
                                            .child(Label::new("Error Creating Dev Container")),
                                    )
                                    // Below the row rather than in it, where a
                                    // reason of several sentences would be cut.
                                    .child(
                                        div().px_3().pb_1().child(
                                            Label::new(message)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted)
                                                .buffer_font(cx),
                                        ),
                                    ),
                            ),
                        )
                        .child(ListSeparator)
                        .child(self.render_dev_container_error_action(
                            "devcontainer-retry",
                            &state.retry_entry,
                            IconName::RotateCw,
                            "Retry",
                            |this, window, cx| {
                                let config = this.last_dev_container_config.clone();
                                this.create_dev_container_of_project(config, window, cx);
                            },
                            window,
                            cx,
                        ))
                        .when(can_edit_configuration, |this| {
                            this.child(self.render_dev_container_error_action(
                                "devcontainer-edit-configuration",
                                &state.edit_configuration_entry,
                                IconName::Pencil,
                                "Open devcontainer.json",
                                |this, window, cx| {
                                    let config = this.last_dev_container_config.clone();
                                    this.edit_in_dev_container_json(config, window, cx);
                                },
                                window,
                                cx,
                            ))
                        })
                        .child(self.render_dev_container_error_action(
                            "devcontainer-see-log",
                            &state.view_logs_entry,
                            IconName::File,
                            "Show Log",
                            |_, window, cx| {
                                window.dispatch_action(Box::new(ShowDevContainerLog), cx);
                                cx.emit(DismissEvent);
                                cx.notify();
                            },
                            window,
                            cx,
                        ))
                        .child(self.render_dev_container_error_action(
                            "devcontainer-go-back",
                            &state.back_entry,
                            IconName::Exit,
                            "Exit",
                            |this, window, cx| {
                                this.cancel(&menu::Cancel, window, cx);
                                cx.notify();
                            },
                            window,
                            cx,
                        ))
                        .into_any_element(),
                )
                .entry(state.retry_entry.clone());
                if can_edit_configuration {
                    view = view.entry(state.edit_configuration_entry.clone());
                }
                view.entry(state.view_logs_entry.clone())
                    .entry(state.back_entry.clone())
                    .render(window, cx)
                    .into_any_element()
            }
            DevContainerCreationProgress::SelectingConfig => {
                self.render_config_selection(window, cx).into_any_element()
            }
            DevContainerCreationProgress::Creating => {
                let entries = [&state.view_logs_entry, &state.back_entry];
                if !entries
                    .iter()
                    .any(|entry| entry.focus_handle.contains_focused(window, cx))
                {
                    state.view_logs_entry.focus_handle.focus(window, cx);
                }
                let view = Navigable::new(
                    div()
                        .child(
                        v_flex()
                            .pb_1()
                            .child(
                                ModalHeader::new().child(
                                    Headline::new("Dev Containers").size(HeadlineSize::XSmall),
                                ),
                            )
                            .child(ListSeparator)
                            .child(
                                ListItem::new("creating")
                                    .inset(true)
                                    .spacing(ui::ListItemSpacing::Sparse)
                                    .disabled(true)
                                    .start_slot(
                                        Icon::new(IconName::ArrowCircle)
                                            .color(Color::Muted)
                                            .with_rotate_animation(2),
                                    )
                                    .child(
                                        h_flex()
                                            .opacity(0.6)
                                            .gap_1()
                                            .child(Label::new(
                                                match self.dev_container_build_mode {
                                                    DevContainerBuildMode::Reuse => {
                                                        "Starting Dev Container"
                                                    }
                                                    DevContainerBuildMode::Rebuild
                                                    | DevContainerBuildMode::RebuildWithoutCache => {
                                                        "Rebuilding Dev Container"
                                                    }
                                                },
                                            ))
                                            .child(LoadingLabel::new("")),
                                    ),
                            )
                            .child(self.render_dev_container_error_action(
                                "devcontainer-creation-log",
                                &state.view_logs_entry,
                                IconName::File,
                                "Show Log",
                                |_, window, cx| {
                                    window.dispatch_action(Box::new(ShowDevContainerLog), cx);
                                    cx.emit(DismissEvent);
                                },
                                window,
                                cx,
                            ))
                            .child(self.render_dev_container_error_action(
                                "devcontainer-creation-cancel",
                                &state.back_entry,
                                IconName::Close,
                                "Cancel",
                                |this, _, cx| {
                                    cancel_dev_container_creation(&this.workspace, cx);
                                },
                                window,
                                cx,
                            )),
                    )
                        .into_any_element(),
                );
                view.entry(state.view_logs_entry.clone())
                    .entry(state.back_entry.clone())
                    .render(window, cx)
                    .into_any_element()
            }
        }
    }

    fn render_config_selection(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(picker) = &self.dev_container_picker else {
            return div().into_any_element();
        };

        let content = v_flex().pb_1().child(picker.clone().into_any_element());

        picker.focus_handle(cx).focus(window, cx);

        content.into_any_element()
    }

    fn render_create_remote_server(
        &self,
        state: &CreateRemoteServer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ssh_prompt = state.ssh_prompt.clone();

        state.address_editor.update(cx, |editor, cx| {
            if editor.text(cx).is_empty() {
                editor.set_placeholder_text("ssh user@example -p 2222", window, cx);
            }
        });

        let theme = cx.theme();

        v_flex()
            .track_focus(&self.focus_handle(cx))
            .id("create-remote-server")
            .overflow_hidden()
            .size_full()
            .flex_1()
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(theme.colors().border_variant)
                    .child(state.address_editor.clone()),
            )
            .child(
                h_flex()
                    .bg(theme.colors().editor_background)
                    .rounded_b_sm()
                    .w_full()
                    .map(|this| {
                        if let Some(ssh_prompt) = ssh_prompt {
                            this.child(h_flex().w_full().child(ssh_prompt))
                        } else if let Some(address_error) = &state.address_error {
                            this.child(
                                h_flex().p_2().w_full().gap_2().child(
                                    Label::new(address_error.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Error),
                                ),
                            )
                        } else {
                            this.child(
                                h_flex()
                                    .p_2()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        Label::new(
                                            "Enter the command you use to SSH into this server.",
                                        )
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                    )
                                    .child(
                                        Button::new("learn-more", "Learn More")
                                            .label_size(LabelSize::Small)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::XSmall),
                                            )
                                            .on_click(|_, _, cx| {
                                                cx.open_url(
                                                    "https://zed.dev/docs/remote-development",
                                                );
                                            }),
                                    ),
                            )
                        }
                    }),
            )
    }

    #[cfg(target_os = "windows")]
    fn render_add_wsl_distro(
        &self,
        state: &AddWslDistro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let connection_prompt = state.connection_prompt.clone();

        state.picker.update(cx, |picker, cx| {
            picker.focus_handle(cx).focus(window, cx);
        });

        v_flex()
            .id("add-wsl-distro")
            .overflow_hidden()
            .size_full()
            .flex_1()
            .map(|this| {
                if let Some(connection_prompt) = connection_prompt {
                    this.child(connection_prompt)
                } else {
                    this.child(state.picker.clone())
                }
            })
    }

    fn render_view_options(
        &mut self,
        options: ViewServerOptionsState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let last_entry = options.entries().last().unwrap();

        let mut view = Navigable::new(
            div()
                .track_focus(&self.focus_handle(cx))
                .size_full()
                .child(match &options {
                    ViewServerOptionsState::Ssh { connection, .. } => SshConnectionHeader {
                        connection_string: connection.host.to_string().into(),
                        paths: Default::default(),
                        nickname: connection.nickname.clone().map(|s| s.into()),
                        is_wsl: false,
                        is_devcontainer: false,
                    }
                    .render(window, cx)
                    .into_any_element(),
                    ViewServerOptionsState::Wsl { connection, .. } => SshConnectionHeader {
                        connection_string: connection.distro_name.clone().into(),
                        paths: Default::default(),
                        nickname: None,
                        is_wsl: true,
                        is_devcontainer: false,
                    }
                    .render(window, cx)
                    .into_any_element(),
                })
                .child(
                    v_flex()
                        .pb_1()
                        .child(ListSeparator)
                        .map(|this| match &options {
                            ViewServerOptionsState::Ssh {
                                connection,
                                entries,
                                server_index,
                            } => this.child(self.render_edit_ssh(
                                connection,
                                *server_index,
                                entries,
                                window,
                                cx,
                            )),
                            ViewServerOptionsState::Wsl {
                                connection,
                                entries,
                                server_index,
                            } => this.child(self.render_edit_wsl(
                                connection,
                                *server_index,
                                entries,
                                window,
                                cx,
                            )),
                        })
                        .child(ListSeparator)
                        .child({
                            div()
                                .id("ssh-options-copy-server-address")
                                .track_focus(&last_entry.focus_handle)
                                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                                    this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                                    cx.focus_self(window);
                                    cx.notify();
                                }))
                                .child(
                                    ListItem::new("go-back")
                                        .toggle_state(
                                            last_entry.focus_handle.contains_focused(window, cx),
                                        )
                                        .inset(true)
                                        .spacing(ui::ListItemSpacing::Sparse)
                                        .start_slot(
                                            Icon::new(IconName::ArrowLeft).color(Color::Muted),
                                        )
                                        .child(Label::new("Go Back"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.mode =
                                                Mode::default_mode(&this.ssh_config_servers, cx);
                                            cx.focus_self(window);
                                            cx.notify()
                                        })),
                                )
                        }),
                )
                .into_any_element(),
        );

        for entry in options.entries() {
            view = view.entry(entry.clone());
        }

        view.render(window, cx).into_any_element()
    }

    fn render_edit_wsl(
        &self,
        connection: &WslConnectionOptions,
        index: WslServerIndex,
        entries: &[NavigableEntry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let distro_name = SharedString::new(connection.distro_name.clone());

        v_flex().child({
            fn remove_wsl_distro(
                remote_servers: Entity<RemoteServerProjects>,
                index: WslServerIndex,
                distro_name: SharedString,
                window: &mut Window,
                cx: &mut App,
            ) {
                let prompt_message = format!("Remove WSL distro `{}`?", distro_name);

                let confirmation = window.prompt(
                    PromptLevel::Warning,
                    &prompt_message,
                    None,
                    &["Yes, remove it", "No, keep it"],
                    cx,
                );

                cx.spawn(async move |cx| {
                    if confirmation.await.ok() == Some(0) {
                        remote_servers.update(cx, |this, cx| {
                            this.delete_wsl_distro(index, cx);
                        });
                        remote_servers.update(cx, |this, cx| {
                            this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                            cx.notify();
                        });
                    }
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
            div()
                .id("wsl-options-remove-distro")
                .track_focus(&entries[0].focus_handle)
                .on_action(cx.listener({
                    let distro_name = distro_name.clone();
                    move |_, _: &menu::Confirm, window, cx| {
                        remove_wsl_distro(cx.entity(), index, distro_name.clone(), window, cx);
                    }
                }))
                .child(
                    ListItem::new("remove-distro")
                        .toggle_state(entries[0].focus_handle.contains_focused(window, cx))
                        .inset(true)
                        .spacing(ui::ListItemSpacing::Sparse)
                        .start_slot(Icon::new(IconName::Trash).color(Color::Error))
                        .child(Label::new("Remove Distro").color(Color::Error))
                        .on_click(cx.listener(move |_, _, window, cx| {
                            remove_wsl_distro(cx.entity(), index, distro_name.clone(), window, cx);
                        })),
                )
        })
    }

    fn render_edit_ssh(
        &self,
        connection: &SshConnectionOptions,
        index: SshServerIndex,
        entries: &[NavigableEntry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let connection_string = SharedString::new(connection.host.to_string());

        v_flex()
            .child({
                let label = if connection.nickname.is_some() {
                    "Edit Nickname"
                } else {
                    "Add Nickname to Server"
                };
                div()
                    .id("ssh-options-add-nickname")
                    .track_focus(&entries[0].focus_handle)
                    .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                        this.mode = Mode::EditNickname(EditNicknameState::new(index, window, cx));
                        cx.notify();
                    }))
                    .child(
                        ListItem::new("add-nickname")
                            .toggle_state(entries[0].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Pencil).color(Color::Muted))
                            .child(Label::new(label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.mode =
                                    Mode::EditNickname(EditNicknameState::new(index, window, cx));
                                cx.notify();
                            })),
                    )
            })
            .child({
                let workspace = self.workspace.clone();
                fn callback(
                    workspace: WeakEntity<Workspace>,
                    connection_string: SharedString,
                    cx: &mut App,
                ) {
                    cx.write_to_clipboard(ClipboardItem::new_string(connection_string.to_string()));
                    workspace
                        .update(cx, |this, cx| {
                            struct SshServerAddressCopiedToClipboard;
                            let notification = format!(
                                "Copied server address ({}) to clipboard",
                                connection_string
                            );

                            this.show_toast(
                                Toast::new(
                                    NotificationId::composite::<SshServerAddressCopiedToClipboard>(
                                        connection_string.clone(),
                                    ),
                                    notification,
                                )
                                .autohide(),
                                cx,
                            );
                        })
                        .ok();
                }
                div()
                    .id("ssh-options-copy-server-address")
                    .track_focus(&entries[1].focus_handle)
                    .on_action({
                        let connection_string = connection_string.clone();
                        let workspace = self.workspace.clone();
                        move |_: &menu::Confirm, _, cx| {
                            callback(workspace.clone(), connection_string.clone(), cx);
                        }
                    })
                    .child(
                        ListItem::new("copy-server-address")
                            .toggle_state(entries[1].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Copy).color(Color::Muted))
                            .child(Label::new("Copy Server Address"))
                            .end_slot(Label::new(connection_string.clone()).color(Color::Muted))
                            .show_end_slot_on_hover()
                            .on_click({
                                let connection_string = connection_string.clone();
                                move |_, _, cx| {
                                    callback(workspace.clone(), connection_string.clone(), cx);
                                }
                            }),
                    )
            })
            .child({
                fn remove_ssh_server(
                    remote_servers: Entity<RemoteServerProjects>,
                    index: SshServerIndex,
                    connection_string: SharedString,
                    window: &mut Window,
                    cx: &mut App,
                ) {
                    let prompt_message = format!("Remove server `{}`?", connection_string);

                    let confirmation = window.prompt(
                        PromptLevel::Warning,
                        &prompt_message,
                        None,
                        &["Yes, remove it", "No, keep it"],
                        cx,
                    );

                    cx.spawn(async move |cx| {
                        if confirmation.await.ok() == Some(0) {
                            remote_servers.update(cx, |this, cx| {
                                this.delete_ssh_server(index, cx);
                            });
                            remote_servers.update(cx, |this, cx| {
                                this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                                cx.notify();
                            });
                        }
                        anyhow::Ok(())
                    })
                    .detach_and_log_err(cx);
                }
                div()
                    .id("ssh-options-copy-server-address")
                    .track_focus(&entries[2].focus_handle)
                    .on_action(cx.listener({
                        let connection_string = connection_string.clone();
                        move |_, _: &menu::Confirm, window, cx| {
                            remove_ssh_server(
                                cx.entity(),
                                index,
                                connection_string.clone(),
                                window,
                                cx,
                            );
                        }
                    }))
                    .child(
                        ListItem::new("remove-server")
                            .toggle_state(entries[2].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Trash).color(Color::Error))
                            .child(Label::new("Remove Server").color(Color::Error))
                            .on_click(cx.listener(move |_, _, window, cx| {
                                remove_ssh_server(
                                    cx.entity(),
                                    index,
                                    connection_string.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
            })
    }

    fn render_edit_nickname(
        &self,
        state: &EditNicknameState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(connection) = RemoteSettings::get_global(cx)
            .ssh_connections()
            .nth(state.index.0)
        else {
            return v_flex()
                .id("ssh-edit-nickname")
                .track_focus(&self.focus_handle(cx));
        };

        let connection_string = connection.host.clone();
        let nickname = connection.nickname.map(|s| s.into());

        v_flex()
            .id("ssh-edit-nickname")
            .track_focus(&self.focus_handle(cx))
            .child(
                SshConnectionHeader {
                    connection_string: connection_string.into(),
                    paths: Default::default(),
                    nickname,
                    is_wsl: false,
                    is_devcontainer: false,
                }
                .render(window, cx),
            )
            .child(
                h_flex()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(state.editor.clone()),
            )
    }

    fn render_default(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(self.default_picker.clone())
            .into_any_element()
    }

    fn create_host_from_ssh_config(
        &mut self,
        ssh_config_host: &SharedString,
        cx: &mut Context<'_, Self>,
    ) -> SshServerIndex {
        let new_ix = RemoteSettings::get_global(cx).ssh_connections().count();

        self.add_ssh_server(
            SshConnectionOptions {
                host: ssh_config_host.to_string().into(),
                ..SshConnectionOptions::default()
            },
            cx,
        );
        self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
        SshServerIndex(new_ix)
    }
}

fn spawn_ssh_config_watch(
    fs: Arc<dyn Fs>,
    window: &mut Window,
    cx: &Context<RemoteServerProjects>,
) -> Task<()> {
    enum ConfigSource {
        User(String),
        Global(String),
    }

    let mut streams = Vec::new();
    let mut tasks = Vec::new();

    // Setup User Watcher
    let user_path = user_ssh_config_file();
    info!("SSH: Watching User Config at: {:?}", user_path);

    // We clone 'fs' here because we might need it again for the global watcher.
    let (user_s, user_t) = watch_config_file(cx.background_executor(), fs.clone(), user_path);
    streams.push(user_s.map(ConfigSource::User).boxed());
    tasks.push(user_t);

    // Setup Global Watcher
    if let Some(gp) = global_ssh_config_file() {
        info!("SSH: Watching Global Config at: {:?}", gp);
        let (global_s, global_t) =
            watch_config_file(cx.background_executor(), fs, gp.to_path_buf());
        streams.push(global_s.map(ConfigSource::Global).boxed());
        tasks.push(global_t);
    } else {
        debug!("SSH: No Global Config defined.");
    }

    // Combine into a single stream so that only one is parsed at once.
    let mut merged_stream = futures::stream::select_all(streams);

    cx.spawn_in(window, async move |remote_server_projects, cx| {
        let _tasks = tasks; // Keeps the background watchers alive
        let mut global_hosts = BTreeSet::default();
        let mut user_hosts = BTreeSet::default();

        while let Some(event) = merged_stream.next().await {
            match event {
                ConfigSource::Global(content) => {
                    global_hosts = parse_ssh_config_hosts(&content);
                }
                ConfigSource::User(content) => {
                    user_hosts = parse_ssh_config_hosts(&content);
                }
            }

            // Sync to Model
            if remote_server_projects
                .update_in(cx, |project, window, cx| {
                    project.ssh_config_servers = global_hosts
                        .iter()
                        .chain(user_hosts.iter())
                        .map(SharedString::from)
                        .collect();
                    project.refresh_default_picker(window, cx);
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        }
    })
}

fn get_text(element: &Entity<Editor>, cx: &mut App) -> String {
    element.read(cx).text(cx).trim().to_string()
}

struct DevContainerCreationNotification;

/// The creations of dev containers that can be cancelled, by workspace.
#[derive(Default)]
struct DevContainerCreations(std::collections::HashMap<EntityId, oneshot::Sender<()>>);

impl Global for DevContainerCreations {}

fn cancel_dev_container_creation(workspace: &WeakEntity<Workspace>, cx: &mut App) {
    let cancel = cx
        .default_global::<DevContainerCreations>()
        .0
        .remove(&workspace.entity_id());
    if let Some(cancel) = cancel {
        // The creation is over when nothing listens anymore.
        cancel.send(()).ok();
    }
}

/// Opens a connection to the remote server of the host that is only used to
/// create the dev container, and makes the creation go through it. The
/// connection of the project is used when that fails.
async fn connect_to_host_of_creation(
    host: &mut DevContainerHost,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<Entity<RemoteClient>> {
    let connection_options = host.options.connection_options();
    let connecting = cx
        .update(|_, cx| remote_connection::connect_reusing_pool(connection_options, cx))
        .log_err()?;
    let host_client = connecting
        .await
        .map_err(|error| error.context("connecting to the host of the dev container"))
        .log_err()
        .flatten()?;
    host.client = host_client.read_with(cx, |host_client, _| host_client.proto_client());
    Some(host_client)
}

/// Stops the remote server that [`connect_to_host_of_creation`] started,
/// which otherwise waits for its idle timeout as nothing reconnects to it.
async fn shut_down_host_of_creation(
    host_client: Option<Entity<RemoteClient>>,
    cx: &mut gpui::AsyncApp,
) {
    let Some(host_client) = host_client else {
        return;
    };
    let shutdown = host_client.update(cx, |host_client, cx| {
        host_client.shutdown_processes(
            Some(rpc::proto::ShutdownRemoteServer {}),
            cx.background_executor().clone(),
        )
    });
    if let Some(shutdown) = shutdown {
        shutdown.await;
    }
}

fn show_dev_container_late_failure(
    workspace: &WeakEntity<Workspace>,
    failure: String,
    cx: &mut gpui::AsyncApp,
) {
    struct DevContainerLateFailureNotification;

    workspace
        .update(cx, |workspace, cx| {
            workspace.show_notification(
                NotificationId::unique::<DevContainerLateFailureNotification>(),
                cx,
                |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(failure, cx)
                            .primary_message("Show Log")
                            .primary_icon(IconName::File)
                            .primary_on_click(|window, cx| {
                                window.dispatch_action(Box::new(ShowDevContainerLog), cx);
                            })
                    })
                },
            );
        })
        .ok();
}

fn dev_container_creation_notification_id() -> NotificationId {
    NotificationId::unique::<DevContainerCreationNotification>()
}

fn show_dev_container_creation_notification(
    workspace: &WeakEntity<Workspace>,
    build_mode: DevContainerBuildMode,
    cx: &mut App,
) {
    let message = match build_mode {
        DevContainerBuildMode::Reuse => "Starting the dev container…",
        DevContainerBuildMode::Rebuild | DevContainerBuildMode::RebuildWithoutCache => {
            "Rebuilding the dev container…"
        }
    };
    let creating_workspace = workspace.clone();
    workspace
        .update(cx, |workspace, cx| {
            workspace.show_notification(dev_container_creation_notification_id(), cx, |cx| {
                cx.new(|cx| {
                    MessageNotification::new(message, cx)
                        .primary_message("Show Log")
                        .primary_icon(IconName::File)
                        .primary_on_click(|window, cx| {
                            window.dispatch_action(Box::new(ShowDevContainerLog), cx);
                        })
                        .secondary_message("Cancel")
                        .secondary_icon(IconName::Close)
                        .secondary_on_click(move |_, cx| {
                            cancel_dev_container_creation(&creating_workspace, cx);
                        })
                        .show_suppress_button(false)
                })
            });
        })
        .ok();
}

impl ModalView for RemoteServerProjects {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        let is_creating_dev_container = matches!(
            &self.mode,
            Mode::CreateRemoteDevContainer(CreateRemoteDevContainer {
                progress: DevContainerCreationProgress::Creating,
                ..
            })
        );
        if is_creating_dev_container && !self.allow_dismissal {
            // The creation goes on without the modal, which would otherwise
            // hide its log for as long as it runs.
            self.creates_dev_container_in_background = true;
            show_dev_container_creation_notification(
                &self.workspace,
                self.dev_container_build_mode,
                cx,
            );
            return DismissDecision::Dismiss(true);
        }
        DismissDecision::Dismiss(self.allow_dismissal)
    }
}

impl Focusable for RemoteServerProjects {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.mode {
            Mode::Default => self.default_picker.focus_handle(cx),
            Mode::ProjectPicker(picker) => picker.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl EventEmitter<DismissEvent> for RemoteServerProjects {}

impl Render for RemoteServerProjects {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .elevation_3(cx)
            .w(rems(34.))
            .key_context("RemoteServerModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.focus_handle(cx).focus(window, cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if matches!(this.mode, Mode::Default) {
                    cx.emit(DismissEvent)
                }
            }))
            .child(match &self.mode {
                Mode::Default => self.render_default(window, cx).into_any_element(),
                Mode::ViewServerOptions(state) => self
                    .render_view_options(state.clone(), window, cx)
                    .into_any_element(),
                Mode::ProjectPicker(element) => element.clone().into_any_element(),
                Mode::CreateRemoteServer(state) => self
                    .render_create_remote_server(state, window, cx)
                    .into_any_element(),
                Mode::CreateRemoteDevContainer(state) => self
                    .render_create_dev_container(state, window, cx)
                    .into_any_element(),
                Mode::EditNickname(state) => self
                    .render_edit_nickname(state, window, cx)
                    .into_any_element(),
                #[cfg(target_os = "windows")]
                Mode::AddWslDistro(state) => self
                    .render_add_wsl_distro(state, window, cx)
                    .into_any_element(),
            })
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    fn ssh_config_entry(host: &'static str) -> RemoteEntry {
        RemoteEntry::SshConfig {
            host: SharedString::from(host),
        }
    }

    #[test]
    fn test_filter_sync_repopulates_after_rebuild() {
        let entries = vec![ssh_config_entry("alpha"), ssh_config_entry("beta")];
        let mut state = DefaultState {
            filter_data: Arc::new(FilterData::build(&entries)),
            servers: entries,
            filtered_servers: None,
        };

        state.filter_sync("alp");
        let filtered = state.filtered_servers.as_ref().expect("should filter");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].server_index, 0);
        assert!(!filtered[0].host_positions.is_empty());

        // The filtered index resolves back into the original server list.
        match &state.servers[filtered[0].server_index] {
            RemoteEntry::SshConfig { host, .. } => assert_eq!(host.as_ref(), "alpha"),
            _ => panic!("expected SshConfig"),
        }

        state.filter_sync("");
        assert!(state.filtered_servers.is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use util::path;

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    #[gpui::test]
    async fn test_ssh_config_changes_refresh_rendered_hosts(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let fs = app_state.fs.as_fake();
        let config_path = user_ssh_config_file();
        fs.create_dir(config_path.parent().expect("SSH config has a parent"))
            .await
            .expect("create SSH config directory");
        fs.insert_file(&config_path, Vec::new()).await;

        let project = Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            let weak = cx.weak_entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                RemoteServerProjects::new(false, fs.clone(), window, weak, cx)
            });
        });
        cx.run_until_parked();

        // Settle the initial picker refresh before discovery changes its item count.
        fs.insert_file(&config_path, b"Host alpha beta\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-alpha").is_some());
        assert!(cx.debug_bounds("remote-server-beta").is_some());

        fs.insert_file(&config_path, b"Host beta\n".to_vec()).await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-alpha").is_none());
        assert!(cx.debug_bounds("remote-server-beta").is_some());

        fs.insert_file(&config_path, Vec::new()).await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-beta").is_none());
    }

    #[gpui::test]
    async fn test_ssh_config_changes_refresh_filtered_hosts(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let fs = app_state.fs.as_fake();
        let config_path = user_ssh_config_file();
        fs.create_dir(config_path.parent().expect("SSH config has a parent"))
            .await
            .expect("create SSH config directory");
        fs.insert_file(&config_path, b"Host beta\n".to_vec()).await;

        let project = Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let modal = workspace.update_in(cx, |workspace, window, cx| {
            let weak = cx.weak_entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                RemoteServerProjects::new(false, fs.clone(), window, weak, cx)
            });
            workspace
                .active_modal::<RemoteServerProjects>(cx)
                .expect("remote projects modal is open")
        });
        cx.run_until_parked();
        modal.update_in(cx, |modal, window, cx| {
            modal.default_picker.update(cx, |picker, cx| {
                picker.set_query("be", window, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-beta").is_some());

        fs.insert_file(&config_path, b"Host alpha beta berry\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-alpha").is_none());
        assert!(cx.debug_bounds("remote-server-beta").is_some());
        assert!(cx.debug_bounds("remote-server-berry").is_some());

        fs.insert_file(&config_path, b"Host alpha berry\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("remote-server-alpha").is_none());
        assert!(cx.debug_bounds("remote-server-beta").is_none());
        assert!(cx.debug_bounds("remote-server-berry").is_some());
        assert_eq!(
            modal.read_with(cx, |modal, cx| modal.default_picker.read(cx).query(cx)),
            "be"
        );
    }

    #[gpui::test]
    async fn test_create_host_from_ssh_config_returns_new_connection_index(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let fs: Arc<dyn Fs> = app_state.fs.clone();

        cx.update(|cx| {
            update_settings_file(fs.clone(), cx, |settings, _| {
                settings.remote.ssh_connections = Some(vec![SshConnection {
                    host: "host-a.example".to_string(),
                    projects: BTreeSet::from_iter([RemoteProject {
                        paths: vec!["/path/to/project-a".to_string()],
                    }]),
                    ..Default::default()
                }]);
            });
        });
        cx.run_until_parked();

        let project = Project::test(fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let modal = workspace.update_in(cx, |_workspace, window, cx| {
            let weak = cx.weak_entity();
            cx.new(|cx| RemoteServerProjects::new(false, fs.clone(), window, weak, cx))
        });

        let host_b = SharedString::from("host-b.example");
        let new_index = modal.update(cx, |modal, cx| {
            modal.create_host_from_ssh_config(&host_b, cx)
        });
        cx.run_until_parked();

        let connections = cx.update(|_, cx| {
            RemoteSettings::get_global(cx)
                .ssh_connections()
                .collect::<Vec<_>>()
        });

        assert_eq!(connections.len(), 2);
        assert_eq!(connections[0].host, "host-a.example");
        assert_eq!(connections[1].host, "host-b.example");
        assert_eq!(
            connections[new_index.0].host, "host-b.example",
            "returned index should point at the newly created host"
        );

        assert_eq!(connections[0].projects.len(), 1);
        assert!(connections[new_index.0].projects.is_empty());
    }

    #[gpui::test]
    async fn test_project_picker_resolves_dot_relative_to_home_dir(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/remote/home"),
                serde_json::json!({
                    "remote_file": "Content",
                    "sub": {},
                }),
            )
            .await;

        // A freshly connected remote project has no worktrees yet.
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let modal = workspace.update_in(cx, |_workspace, window, cx| {
            let weak = cx.weak_entity();
            cx.new(|cx| {
                RemoteServerProjects::project_picker(
                    false,
                    ServerIndex::Ssh(SshServerIndex(0)),
                    remote::MockConnectionOptions { id: 0 }.into(),
                    project.clone(),
                    RemotePathBuf::from_str(path!("/remote/home"), PathStyle::local()),
                    window,
                    cx,
                    weak,
                )
            })
        });
        cx.run_until_parked();

        let picker = modal.read_with(cx, |modal, cx| match &modal.mode {
            Mode::ProjectPicker(project_picker) => project_picker.read(cx).picker.clone(),
            _ => panic!("expected project picker mode"),
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("./", window, cx);
        });
        cx.run_until_parked();

        let candidates =
            picker.read_with(cx, |picker, _| picker.delegate.collect_match_candidates());
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate == "remote_file"),
            "`./` should resolve against the remote home dir, got {candidates:?}"
        );
        assert!(
            candidates.iter().any(|candidate| candidate == "sub"),
            "`./` should resolve against the remote home dir, got {candidates:?}"
        );
    }
}
