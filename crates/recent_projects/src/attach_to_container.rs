use std::{path::PathBuf, sync::Arc};

use dev_container::{
    ContainerEngine, DevContainerHost, RunningContainer, attach_to_container, running_containers,
};
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, PromptLevel, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use remote::{DockerConnectionOptions, RemoteClient, RemoteConnectionOptions};
use remote_connection::{connect_with_modal, dismiss_connection_modal};
use ui::{
    ActiveTheme as _, Button, Clickable as _, Color, FluentBuilder as _, Icon, IconName,
    IntoElement, KeyBinding, Label, LabelCommon, ListItem, ListItemSpacing, ParentElement, Render,
    Styled, Toggleable, h_flex, rems, rems_from_px, v_flex,
};
use util::ResultExt as _;
use workspace::{
    ModalView, MultiWorkspace, OpenMode, OpenOptions, notifications::DetachAndPromptErr,
    with_active_or_new_workspace,
};

use crate::{default_open_in_new_window, open_remote_project};

pub(crate) fn open_attach_to_container_modal(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let project = workspace.project().read(cx);
        let engine = ContainerEngine::from_project(project, cx);
        // The window of a container whose engine runs on another machine has
        // no connection to that machine's remote server, which is what lists
        // its containers.
        let engine_host = match project.remote_connection_options(cx) {
            Some(RemoteConnectionOptions::Docker(options)) => options.host.clone(),
            _ => None,
        };
        let workspace_entity = cx.entity();
        cx.spawn_in(window, async move |workspace, cx| {
            let mut engine = engine;
            let mut host_client = None;
            if let Some(options) = engine_host {
                let connecting = cx.update(|window, cx| {
                    connect_with_modal(&workspace_entity, options.connection_options(), window, cx)
                });
                let client = match connecting {
                    Ok(connecting) => connecting.await,
                    Err(error) => Err(error),
                };
                let client = match client {
                    Ok(Some(client)) => client,
                    Ok(None) => return,
                    Err(error) => {
                        dismiss_connection_modal(&workspace_entity, cx);
                        cx.prompt(
                            PromptLevel::Critical,
                            "Failed to list the running containers",
                            Some(&format!("{error:#}")),
                            &["OK"],
                        )
                        .await
                        .ok();
                        return;
                    }
                };
                engine.host = Some(DevContainerHost {
                    options,
                    client: client.read_with(cx, |client, _| client.proto_client()),
                });
                host_client = Some(client);
            }
            let containers = cx
                .background_spawn({
                    let engine = engine.clone();
                    async move { running_containers(&engine).await }
                })
                .await;
            let containers = match containers {
                Ok(containers) => containers,
                Err(error) => {
                    dismiss_connection_modal(&workspace_entity, cx);
                    cx.prompt(
                        PromptLevel::Critical,
                        "Failed to list the running containers",
                        Some(&error.to_string()),
                        &["OK"],
                    )
                    .await
                    .ok();
                    return;
                }
            };
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        AttachToContainerModal::new(engine, host_client, containers, window, cx)
                    });
                })
                .log_err();
        })
        .detach();
    });
}

struct AttachToContainerModal {
    picker: Entity<Picker<AttachToContainerDelegate>>,
}

impl AttachToContainerModal {
    fn new(
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        containers: Vec<RunningContainer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = AttachToContainerDelegate {
            modal: cx.weak_entity(),
            engine,
            _host_client: host_client,
            matches: containers.clone(),
            containers,
            selected_index: 0,
            opens_in_new_window: default_open_in_new_window(cx),
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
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
    modal: WeakEntity<AttachToContainerModal>,
    engine: ContainerEngine,
    /// Keeps the connection to the machine of the engine open while the
    /// containers are listed, when the window is not connected to it.
    _host_client: Option<Entity<RemoteClient>>,
    containers: Vec<RunningContainer>,
    matches: Vec<RunningContainer>,
    selected_index: usize,
    /// Whether confirming opens a new window, and the secondary confirm
    /// reuses this one, or the other way around.
    opens_in_new_window: bool,
}

impl PickerDelegate for AttachToContainerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "attach to container"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select a running container to attach to…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.containers.is_empty() {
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
        let engine = self.engine.clone();
        let host = engine.host.as_ref().map(|host| host.options.clone());
        let app_state = workspace::AppState::global(cx);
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
        cx.spawn_in(window, async move |_, cx| {
            let (connection, workspace_folder) = cx
                .background_spawn(async move { attach_to_container(&engine, &container).await })
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            open_remote_project(
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: connection.name,
                    remote_user: connection.remote_user,
                    container_id: connection.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: connection.use_podman,
                    engine: connection.engine,
                    remote_env: connection.remote_env,
                    host,
                }),
                vec![PathBuf::from(workspace_folder)],
                app_state,
                open_options,
                cx,
            )
            .await?;
            anyhow::Ok(())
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
        let focus_handle = self.modal.upgrade()?.focus_handle(cx);
        let (confirm_label, secondary_label) = if self.opens_in_new_window {
            ("Attach in New Window", "Attach in This Window")
        } else {
            ("Attach in This Window", "Attach in New Window")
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
                        .gap_2()
                        .child(Label::new(container.name.clone()))
                        .child(Label::new(container.image.clone()).color(Color::Muted)),
                ),
        )
    }
}
