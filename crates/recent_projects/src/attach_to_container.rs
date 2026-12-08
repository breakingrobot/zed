use std::{collections::HashMap, path::PathBuf, sync::Arc};

use dev_container::{
    AttachedContainer, AttachedContainerConfigurationKind, AttachedForwardPort, ContainerEngine,
    DevContainerHost, RunningContainer, attach_to_container, attached_container,
    attached_container_configuration_path, running_containers,
};
use extension_host::ExtensionStore;
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, PromptLevel, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use remote::{
    DockerConnectionOptions, Interactive, RemoteClient, RemoteConnection, RemoteConnectionOptions,
};
use remote_connection::{connect_in_background, connect_with_modal, dismiss_connection_modal};
use ui::{
    ActiveTheme as _, Button, Clickable as _, Color, FluentBuilder as _, Icon, IconName,
    IntoElement, KeyBinding, Label, LabelCommon, ListItem, ListItemSpacing, ParentElement, Render,
    Styled, Toggleable, h_flex, rems, rems_from_px, v_flex,
};
use util::ResultExt as _;
use workspace::{
    ModalView, MultiWorkspace, OpenMode, OpenOptions, OpenVisible, Workspace,
    notifications::{
        DetachAndPromptErr, NotificationId, show_app_notification,
        simple_message_notification::MessageNotification,
    },
    with_active_or_new_workspace,
};

use crate::{default_open_in_new_window, open_remote_project};

/// What the picker of running containers is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Attach,
    /// Opening the configuration applied when attaching to a container.
    Configure,
}

pub(crate) fn open_attach_to_container_modal(purpose: Purpose, cx: &mut App) {
    with_active_or_new_workspace(cx, move |workspace, window, cx| {
        let engine = connect_to_container_engine(
            workspace,
            "Failed to list the running containers",
            window,
            cx,
        );
        // The container of the window is the likeliest one to configure.
        let current_container = match workspace.project().read(cx).remote_connection_options(cx) {
            Some(RemoteConnectionOptions::Docker(options)) if purpose == Purpose::Configure => {
                Some(options.container_id.clone())
            }
            _ => None,
        };
        cx.spawn_in(window, async move |workspace, cx| {
            let Some((engine, host_client)) = engine.await else {
                return;
            };
            // The list opens before the engine answers, which takes a while
            // on a slow machine or over a connection.
            let modal = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, {
                        let engine = engine.clone();
                        move |window, cx| {
                            AttachToContainerModal::new(purpose, engine, host_client, window, cx)
                        }
                    });
                    workspace
                        .active_modal::<AttachToContainerModal>(cx)
                        .map(|modal| modal.downgrade())
                })
                .log_err()
                .flatten();
            let Some(modal) = modal else {
                return;
            };
            let containers = cx
                .background_spawn(async move { running_containers(&engine).await })
                .await;
            match containers {
                Ok(mut containers) => {
                    if let Some(current_container) = &current_container {
                        containers.sort_by_key(|container| {
                            !is_same_container(&container.id, current_container)
                        });
                    }
                    modal
                        .update_in(cx, |modal, window, cx| {
                            modal.picker.update(cx, |picker, cx| {
                                picker.delegate.containers = containers;
                                picker.delegate.loading = false;
                                picker.refresh(window, cx);
                            });
                        })
                        .ok();
                }
                Err(error) => {
                    if modal.update(cx, |_, cx| cx.emit(DismissEvent)).is_err() {
                        return;
                    }
                    cx.prompt(
                        PromptLevel::Critical,
                        "Failed to list the running containers",
                        Some(&error.to_string()),
                        &["OK"],
                    )
                    .await
                    .ok();
                }
            }
        })
        .detach();
    });
}

/// Engines list containers by the first characters of their ID.
fn is_same_container(id: &str, other_id: &str) -> bool {
    !id.is_empty() && !other_id.is_empty() && (id.starts_with(other_id) || other_id.starts_with(id))
}

/// The engine of the machine the project of the workspace lives on, with
/// the connection to that machine that the window of a container whose
/// engine runs there opens, as it has no connection to the remote server of
/// that machine. Resolves to `None` when the connection is canceled or
/// fails, which is reported with `failure_title`.
pub(crate) fn connect_to_container_engine(
    workspace: &Workspace,
    failure_title: &'static str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Option<(ContainerEngine, Option<Entity<RemoteClient>>)>> {
    let project = workspace.project().read(cx);
    let mut engine = ContainerEngine::from_project(project, cx);
    let engine_host = match project.remote_connection_options(cx) {
        Some(RemoteConnectionOptions::Docker(options)) => options.host.clone(),
        _ => None,
    };
    let workspace_entity = cx.entity();
    cx.spawn_in(window, async move |_, cx| {
        let Some(options) = engine_host else {
            return Some((engine, None));
        };
        let connecting = cx.update(|window, cx| {
            connect_with_modal(&workspace_entity, options.connection_options(), window, cx)
        });
        let client = match connecting {
            Ok(connecting) => connecting.await,
            Err(error) => Err(error),
        };
        let client = match client {
            Ok(Some(client)) => client,
            Ok(None) => return None,
            Err(error) => {
                dismiss_connection_modal(&workspace_entity, cx);
                cx.prompt(
                    PromptLevel::Critical,
                    failure_title,
                    Some(&format!("{error:#}")),
                    &["OK"],
                )
                .await
                .ok();
                return None;
            }
        };
        engine.host = Some(DevContainerHost {
            options,
            client: client.read_with(cx, |client, _| client.proto_client()),
        });
        Some((engine, Some(client)))
    })
}

struct AttachToContainerModal {
    picker: Entity<Picker<AttachToContainerDelegate>>,
}

impl AttachToContainerModal {
    fn new(
        purpose: Purpose,
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = AttachToContainerDelegate {
            purpose,
            modal: cx.weak_entity(),
            engine,
            _host_client: host_client,
            containers: Vec::new(),
            matches: Vec::new(),
            loading: true,
            selected_index: 0,
            opens_in_new_window: default_open_in_new_window(cx),
            focus_handle: None,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.delegate.focus_handle = Some(picker.focus_handle(cx));
            picker
        });
        Self { picker }
    }
}

impl Render for AttachToContainerModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34_f32)).child(self.picker.clone())
    }
}

impl Focusable for AttachToContainerModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for AttachToContainerModal {}
impl ModalView for AttachToContainerModal {}

struct AttachToContainerDelegate {
    purpose: Purpose,
    modal: WeakEntity<AttachToContainerModal>,
    engine: ContainerEngine,
    /// Keeps the connection to the machine of the engine open while the
    /// containers are listed, when the window is not connected to it.
    _host_client: Option<Entity<RemoteClient>>,
    containers: Vec<RunningContainer>,
    matches: Vec<RunningContainer>,
    /// Whether the engine has not answered with the containers yet.
    loading: bool,
    selected_index: usize,
    /// Whether confirming opens a new window, and the secondary confirm
    /// reuses this one, or the other way around.
    opens_in_new_window: bool,
    /// The focus handle of the picker, which the footer cannot read from the
    /// picker while it renders.
    focus_handle: Option<FocusHandle>,
}

impl PickerDelegate for AttachToContainerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "attach to container"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        match self.purpose {
            Purpose::Attach => "Select a running container to attach to…".into(),
            Purpose::Configure => "Select a running container to configure attaching to…".into(),
        }
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.loading {
            "Listing running containers…".into()
        } else if self.containers.is_empty() {
            "No running containers".into()
        } else {
            "No matching containers".into()
        })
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

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_lowercase();
        self.matches = self
            .containers
            .iter()
            .filter(|container| {
                container.name.to_lowercase().contains(&query)
                    || container.image.to_lowercase().contains(&query)
                    || container.id.to_lowercase().starts_with(&query)
            })
            .cloned()
            .collect();
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(container) = self.matches.get(self.selected_index).cloned() else {
            return;
        };
        if self.purpose == Purpose::Configure {
            let kind = if secondary {
                AttachedContainerConfigurationKind::Container
            } else {
                AttachedContainerConfigurationKind::Image
            };
            open_attached_container_configuration(container, kind, window, cx);
            self.dismissed(window, cx);
            return;
        }
        let open_options = OpenOptions {
            requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
            open_mode: if secondary == self.opens_in_new_window {
                OpenMode::Activate
            } else {
                OpenMode::NewWindow
            },
            ..OpenOptions::default()
        };
        let failure_message = format!("Failed to attach to {}", container.name);
        let app_state = workspace::AppState::global(cx);
        let engine = self.engine.clone();
        cx.spawn_in(window, async move |_, cx| {
            open_attached_container(engine, container, app_state, open_options, cx).await
        })
        .detach_and_prompt_err(&failure_message, window, cx, |error, _, _| {
            Some(format!("{error:#}"))
        });
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }
        let focus_handle = self.focus_handle.clone()?;
        let (confirm_label, secondary_label) = match self.purpose {
            Purpose::Configure => ("Configure Image", "Configure Container"),
            Purpose::Attach if self.opens_in_new_window => {
                ("Attach in New Window", "Attach in This Window")
            }
            Purpose::Attach => ("Attach in This Window", "Attach in New Window"),
        };
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("attach-secondary", secondary_label)
                        .key_binding(
                            KeyBinding::for_action_in(&menu::SecondaryConfirm, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        }),
                )
                .child(
                    Button::new("attach", confirm_label)
                        .key_binding(
                            KeyBinding::for_action_in(&menu::Confirm, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let container = self.matches.get(ix)?;
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::Box).color(Color::Muted))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(Label::new(container.name.clone()).truncate())
                        .child(
                            Label::new(container.image.clone())
                                .color(Color::Muted)
                                .truncate(),
                        ),
                ),
        )
    }
}

/// Opens the folder of a running container that its configuration, its
/// dev container metadata or its image names, as the user they name.
pub(crate) async fn open_attached_container(
    engine: ContainerEngine,
    container: RunningContainer,
    app_state: Arc<workspace::AppState>,
    open_options: OpenOptions,
    cx: &mut gpui::AsyncWindowContext,
) -> anyhow::Result<()> {
    let host = engine.host.as_ref().map(|host| host.options.clone());
    let fs = app_state.fs.clone();
    let AttachedContainer {
        connection,
        workspace_folder,
        forward_ports,
        post_attach_commands,
    } = cx
        .background_spawn(async move {
            let target = attach_to_container(&engine, &container).await?;
            let local_environment = std::env::vars_os()
                .filter_map(|(name, value)| {
                    Some((name.into_string().ok()?, value.into_string().ok()?))
                })
                .collect();
            attached_container(fs.as_ref(), &container, target, &local_environment).await
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let connection_options = RemoteConnectionOptions::Docker(DockerConnectionOptions {
        name: connection.name,
        remote_user: connection.remote_user,
        container_id: connection.container_id,
        upload_binary_over_docker_exec: false,
        use_podman: connection.use_podman,
        engine: connection.engine,
        remote_env: connection.remote_env,
        host,
    });
    open_remote_project(
        connection_options.clone(),
        // A remote project is opened at a folder, so a container
        // without one opens at the home folder of its user.
        vec![PathBuf::from(workspace_folder.as_deref().unwrap_or("~"))],
        app_state,
        open_options,
        cx,
    )
    .await?;

    cx.update(|_, cx| {
        ExtensionStore::global(cx).update(cx, |store, cx| {
            for extension in &connection.extension_ids {
                store.install_latest_extension(Arc::from(extension.as_str()), cx);
            }
        })
    })?;
    if !forward_ports.is_empty() || !post_attach_commands.is_empty() {
        // The project just opened, so this is its connection.
        let remote_connection = connect_in_background(connection_options, cx).await?;
        for AttachedForwardPort { service, port } in forward_ports {
            let forwarded = match &service {
                Some(service) => remote_connection.forward_service_port(service, port).await,
                None => remote_connection.forward_port(port).await,
            };
            if let Err(error) = forwarded {
                log::error!("Failed to forward port {port} of the attached container: {error:#}");
                cx.update(|_, cx| {
                    notify_of_attach_failure(
                        format!("Failed to forward port {port} of the attached container."),
                        cx,
                    )
                })?;
            }
        }
        let post_attach = cx.background_spawn(run_post_attach_commands(
            remote_connection,
            post_attach_commands,
            workspace_folder,
        ));
        cx.spawn(async move |cx| {
            let failed_commands = post_attach.await;
            if failed_commands == 0 {
                return;
            }
            cx.update(|_, cx| {
                notify_of_attach_failure(
                    "A postAttachCommand of the attached container failed. The Zed log has its output."
                        .to_string(),
                    cx,
                )
            })
            .log_err();
        })
        .detach();
    }
    anyhow::Ok(())
}

/// Tells about what the configuration of an attached container asked for and
/// could not be done, once the project is open.
fn notify_of_attach_failure(message: String, cx: &mut App) {
    struct AttachedContainerFailure;

    show_app_notification(
        NotificationId::composite::<AttachedContainerFailure>(message.clone()),
        cx,
        move |cx| cx.new(|cx| MessageNotification::new(message.clone(), cx)),
    );
}

/// Runs the `postAttachCommand` of the configuration of an attached
/// container, whose named commands run in parallel, and returns how many of
/// them failed.
async fn run_post_attach_commands(
    connection: Arc<dyn RemoteConnection>,
    commands: Vec<Vec<String>>,
    workspace_folder: Option<String>,
) -> usize {
    let runs = commands.into_iter().map(|command| {
        let connection = connection.clone();
        let workspace_folder = workspace_folder.clone();
        async move {
            let Some((program, arguments)) = command.split_first() else {
                return true;
            };
            let template = match connection.build_command(
                Some(program.clone()),
                arguments,
                &HashMap::default(),
                workspace_folder,
                None,
                Interactive::No,
            ) {
                Ok(template) => template,
                Err(error) => {
                    log::error!("Failed to run the postAttachCommand {command:?}: {error:#}");
                    return false;
                }
            };
            let output = util::command::new_command(&template.program)
                .args(&template.args)
                .envs(&template.env)
                .output()
                .await;
            match output {
                Ok(output) if output.status.success() => true,
                Ok(output) => {
                    log::error!(
                        "The postAttachCommand {command:?} failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    false
                }
                Err(error) => {
                    log::error!("Failed to run the postAttachCommand {command:?}: {error}");
                    false
                }
            }
        }
    });
    futures::future::join_all(runs)
        .await
        .into_iter()
        .filter(|succeeded| !succeeded)
        .count()
}

const DEFAULT_ATTACHED_CONTAINER_CONFIGURATION: &str = r#"// Applied when Zed attaches to {target}.
// See https://zed.dev/docs/dev-containers#attaching-to-a-running-container
{
  // The folder to open.
  // "workspaceFolder": "/workspace",
  // The user to connect as.
  // "remoteUser": "root",
  // "remoteEnv": {},
  // "forwardPorts": [],
  // "postAttachCommand": "",
  // "customizations": { "zed": { "extensions": [] } }
}
"#;

fn open_attached_container_configuration(
    container: RunningContainer,
    kind: AttachedContainerConfigurationKind,
    window: &mut Window,
    cx: &mut App,
) {
    let path = attached_container_configuration_path(&container, kind);
    let target = match kind {
        AttachedContainerConfigurationKind::Image => {
            format!("the containers of the image `{}`", container.image)
        }
        AttachedContainerConfigurationKind::Container => {
            format!("the container `{}`", container.name)
        }
    };
    let fs = workspace::AppState::global(cx).fs.clone();
    let Some(workspace) = window
        .root::<MultiWorkspace>()
        .flatten()
        .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
    else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            if !fs.is_file(&path).await {
                if let Some(directory) = path.parent() {
                    fs.create_dir(directory).await?;
                }
                fs.write(
                    &path,
                    DEFAULT_ATTACHED_CONTAINER_CONFIGURATION
                        .replace("{target}", &target)
                        .as_bytes(),
                )
                .await?;
            }
            workspace
                .update_in(cx, |workspace: &mut Workspace, window, cx| {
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
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to open the attached container configuration",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
}
