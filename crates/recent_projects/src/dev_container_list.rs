use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    attach_to_container::connect_to_container_engine, default_open_in_new_window,
    dev_container_config_of_file, open_remote_project, show_dev_container_modal,
};
use dev_container::{
    ContainerEngine, DevContainerBuildMode, DevContainerSummary, dev_containers, remove_container,
    stop_container,
};
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, PromptLevel, SharedString, Task, WeakEntity, Window, div,
};
use picker::{Picker, PickerDelegate};
use remote::RemoteClient;
use ui::{
    ActiveTheme as _, Button, ButtonCommon as _, Clickable as _, Color, Disableable as _,
    FluentBuilder as _, Icon, IconButton, IconName, IconSize, IntoElement, KeyBinding, Label,
    LabelCommon, LabelSize, ListItem, ListItemSpacing, ParentElement, Render, Styled, Toggleable,
    Tooltip, h_flex, rems, rems_from_px, v_flex,
};
use util::ResultExt as _;
use workspace::{
    DismissDecision, ModalView, MultiWorkspace, OpenMode, OpenOptions,
    notifications::DetachAndPromptErr, with_active_or_new_workspace,
};

pub(crate) fn open_dev_container_list_modal(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let engine =
            connect_to_container_engine(workspace, "Failed to list the dev containers", window, cx);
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
                        |window, cx| DevContainerListModal::new(engine, host_client, window, cx)
                    });
                    workspace
                        .active_modal::<DevContainerListModal>(cx)
                        .map(|modal| modal.downgrade())
                })
                .log_err()
                .flatten();
            let Some(modal) = modal else {
                return;
            };
            let containers = cx
                .background_spawn(async move { dev_containers(&engine).await })
                .await;
            match containers {
                Ok(containers) => {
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
                        "Failed to list the dev containers",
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

struct DevContainerListModal {
    picker: Entity<Picker<DevContainerListDelegate>>,
}

impl DevContainerListModal {
    fn new(
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = DevContainerListDelegate {
            modal: cx.weak_entity(),
            engine,
            _host_client: host_client,
            containers: Vec::new(),
            matches: Vec::new(),
            loading: true,
            selected_index: 0,
            opens_in_new_window: default_open_in_new_window(cx),
            pending_operation: None,
            confirming: false,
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

impl Render for DevContainerListModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34_f32)).child(self.picker.clone())
    }
}

impl Focusable for DevContainerListModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for DevContainerListModal {}
impl ModalView for DevContainerListModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        // Asking to confirm a removal takes the focus from the picker, which
        // would otherwise dismiss it along with the removal.
        DismissDecision::Dismiss(!self.picker.read(cx).delegate.confirming)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Stop,
    Remove,
}

struct DevContainerListDelegate {
    modal: WeakEntity<DevContainerListModal>,
    engine: ContainerEngine,
    /// Keeps the connection to the machine of the engine open while its dev
    /// containers are listed, when the window is not connected to it.
    _host_client: Option<Entity<RemoteClient>>,
    containers: Vec<DevContainerSummary>,
    matches: Vec<DevContainerSummary>,
    /// Whether the engine has not answered with the dev containers yet.
    loading: bool,
    selected_index: usize,
    /// Whether confirming opens a new window, and the secondary confirm
    /// reuses this one, or the other way around.
    opens_in_new_window: bool,
    /// Stopping or removing a container, after which the list is refreshed.
    pending_operation: Option<Task<()>>,
    confirming: bool,
    /// The focus handle of the picker, which the footer cannot read from the
    /// picker while it renders.
    focus_handle: Option<FocusHandle>,
}

fn folder_name(container: &DevContainerSummary) -> SharedString {
    PathBuf::from(&container.local_folder)
        .file_name()
        .map(|name| SharedString::from(name.to_string_lossy().into_owned()))
        .unwrap_or_else(|| container.local_folder.clone().into())
}

impl DevContainerListDelegate {
    fn run_operation(
        &mut self,
        operation: Operation,
        container: DevContainerSummary,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let engine = self.engine.clone();
        self.pending_operation = Some(cx.spawn_in(window, async move |picker, cx| {
            let confirmed = if operation == Operation::Remove {
                picker
                    .update(cx, |picker, _| picker.delegate.confirming = true)
                    .log_err();
                let (message, detail) = if container.running {
                    (
                        format!("Remove the running dev container {}?", container.name),
                        "The container will be stopped and removed. Changes made inside it, outside of the project folder and of its volumes, will be lost.",
                    )
                } else {
                    (
                        format!("Remove the dev container {}?", container.name),
                        "Changes made inside it, outside of the project folder and of its volumes, will be lost.",
                    )
                };
                let answer = cx.prompt(
                    PromptLevel::Warning,
                    &message,
                    Some(detail),
                    &["Remove", "Cancel"],
                );
                let confirmed = answer.await == Ok(0);
                picker
                    .update_in(cx, |picker, window, cx| {
                        picker.delegate.confirming = false;
                        picker.focus(window, cx);
                    })
                    .log_err();
                confirmed
            } else {
                true
            };
            if confirmed {
                let result = cx
                    .background_spawn({
                        let engine = engine.clone();
                        let id = container.id.clone();
                        async move {
                            match operation {
                                Operation::Stop => stop_container(&engine, &id).await,
                                Operation::Remove => remove_container(&engine, &id).await,
                            }?;
                            dev_containers(&engine).await
                        }
                    })
                    .await;
                match result {
                    Ok(containers) => {
                        picker
                            .update_in(cx, |picker, window, cx| {
                                picker.delegate.containers = containers;
                                picker.refresh(window, cx);
                            })
                            .log_err();
                    }
                    Err(error) => {
                        let message = match operation {
                            Operation::Stop => format!("Failed to stop {}", container.name),
                            Operation::Remove => format!("Failed to remove {}", container.name),
                        };
                        cx.prompt(
                            PromptLevel::Critical,
                            &message,
                            Some(&error.to_string()),
                            &["OK"],
                        )
                        .await
                        .ok();
                    }
                }
            }
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.pending_operation = None;
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

impl PickerDelegate for DevContainerListDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "dev containers"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select a dev container to open…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.loading {
            "Listing dev containers…".into()
        } else if self.containers.is_empty() {
            "No dev containers".into()
        } else {
            "No matching dev containers".into()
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
                container.local_folder.to_lowercase().contains(&query)
                    || container.name.to_lowercase().contains(&query)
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
        let folder = PathBuf::from(&container.local_folder);
        let host = self
            .engine
            .host
            .as_ref()
            .map(|host| host.options.connection_options());
        let failure_message = format!("Failed to open {}", container.name);
        cx.spawn_in(window, async move |_, cx| {
            let opened = match host {
                Some(host) => {
                    open_remote_project(host, vec![folder.clone()], app_state, open_options, cx)
                        .await?
                }
                None => {
                    if !app_state.fs.is_dir(&folder).await {
                        anyhow::bail!(
                            "The folder this container was created for no longer exists: {}",
                            folder.display()
                        );
                    }
                    cx.update(|_, cx| {
                        workspace::open_paths(
                            std::slice::from_ref(&folder),
                            app_state,
                            open_options,
                            cx,
                        )
                    })?
                    .await?
                    .window
                }
            };
            // Reopening the dev container of the folder with the configuration
            // this container was created from finds this container.
            let config = container.config_file.map(|config_file| {
                let config_file = PathBuf::from(config_file);
                let config_path = config_file
                    .strip_prefix(&folder)
                    .map(Path::to_path_buf)
                    .unwrap_or(config_file);
                dev_container_config_of_file(config_path)
            });
            opened.update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .workspace()
                    .clone()
                    .update(cx, |workspace, cx| {
                        show_dev_container_modal(
                            workspace,
                            DevContainerBuildMode::Reuse,
                            config.map(|config| vec![config]),
                            window,
                            cx,
                        );
                    });
            })?;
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
        let focus_handle = self.focus_handle.clone()?;
        let (confirm_label, secondary_label) = if self.opens_in_new_window {
            ("Open in New Window", "Open in This Window")
        } else {
            ("Open in This Window", "Open in New Window")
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
                    Button::new("open-secondary", secondary_label)
                        .key_binding(
                            KeyBinding::for_action_in(&menu::SecondaryConfirm, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        }),
                )
                .child(
                    Button::new("open", confirm_label)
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
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let container = self.matches.get(ix)?.clone();
        let (status, status_color) = if container.running {
            ("Running", Color::Success)
        } else {
            ("Stopped", Color::Muted)
        };
        let busy = self.pending_operation.is_some();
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
                        .child(Label::new(folder_name(&container)).truncate())
                        .child(
                            Label::new(container.name.clone())
                                .color(Color::Muted)
                                .truncate(),
                        )
                        .child(
                            div().flex_shrink_0().child(
                                Label::new(status)
                                    .size(LabelSize::Small)
                                    .color(status_color),
                            ),
                        ),
                )
                .end_slot(
                    h_flex()
                        .gap_0p5()
                        .when(container.running, |this| {
                            this.child(
                                IconButton::new(("stop-container", ix), IconName::Stop)
                                    .icon_size(IconSize::Small)
                                    .disabled(busy)
                                    .tooltip(Tooltip::text("Stop Container"))
                                    .on_click(cx.listener({
                                        let container = container.clone();
                                        move |picker, _, window, cx| {
                                            cx.stop_propagation();
                                            picker.delegate.run_operation(
                                                Operation::Stop,
                                                container.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    })),
                            )
                        })
                        .child(
                            IconButton::new(("remove-container", ix), IconName::Trash)
                                .icon_size(IconSize::Small)
                                .disabled(busy)
                                .tooltip(Tooltip::text("Remove Container"))
                                .on_click(cx.listener(move |picker, _, window, cx| {
                                    cx.stop_propagation();
                                    picker.delegate.run_operation(
                                        Operation::Remove,
                                        container.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .show_end_slot_on_hover(),
        )
    }
}
