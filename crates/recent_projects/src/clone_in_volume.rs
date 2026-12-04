use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::Arc,
    time::SystemTime,
};

use dev_container::{
    ContainerEngine, clone_repository_for_volume, container_volumes, explore_volume, remove_volume,
};
use editor::Editor;
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, PromptLevel, Render, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use remote::RemoteClient;
use ui::{
    ActiveTheme as _, Button, ButtonCommon as _, Clickable as _, Color, Disableable as _,
    FluentBuilder as _, Icon, IconButton, IconName, IconSize, InteractiveElement as _, IntoElement,
    KeyBinding, Label, LabelCommon as _, LabelSize, ListItem, ListItemSpacing, ParentElement as _,
    Styled as _, StyledExt as _, Toggleable as _, Tooltip, div, h_flex, rems, rems_from_px, v_flex,
};
use util::ResultExt as _;
use workspace::{
    AppState, DismissDecision, ModalView, MultiWorkspace, OpenMode, OpenOptions, Workspace,
    notifications::DetachAndPromptErr as _, with_active_or_new_workspace,
};
use zed_actions::OpenDevContainer;

use crate::{
    attach_to_container::{connect_to_container_engine, open_attached_container},
    default_open_in_new_window, open_remote_project,
};

/// Which volume a repository is cloned into.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetVolume {
    /// A new volume named after the repository.
    New,
    /// A volume picked among the ones of the engine, or named by the user.
    Named,
}

pub(crate) fn open_clone_in_volume_modal(target_volume: TargetVolume, cx: &mut App) {
    with_active_or_new_workspace(cx, move |workspace, window, cx| {
        let engine =
            connect_to_container_engine(workspace, "Failed to clone a repository", window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let Some((engine, host_client)) = engine.await else {
                return;
            };
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let workspace_handle = cx.weak_entity();
                    workspace.toggle_modal(window, cx, |window, cx| {
                        CloneInVolumeModal::new(
                            target_volume,
                            workspace_handle,
                            engine,
                            host_client,
                            window,
                            cx,
                        )
                    });
                })
                .log_err();
        })
        .detach();
    });
}

struct CloneInVolumeModal {
    target_volume: TargetVolume,
    workspace: WeakEntity<Workspace>,
    /// The engine of the machine of the project, where the repository is
    /// cloned for a volume of that engine.
    engine: ContainerEngine,
    /// Keeps the connection to that machine open when the window is not
    /// connected to it.
    host_client: Option<Entity<RemoteClient>>,
    repository_input: Entity<Editor>,
    focus_handle: FocusHandle,
}

impl CloneInVolumeModal {
    fn new(
        target_volume: TargetVolume,
        workspace: WeakEntity<Workspace>,
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Enter repository URL…", window, cx);
            editor
        });
        let focus_handle = repository_input.focus_handle(cx);
        window.focus(&focus_handle, cx);
        Self {
            target_volume,
            workspace,
            engine,
            host_client,
            repository_input,
            focus_handle,
        }
    }
}

impl Focusable for CloneInVolumeModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CloneInVolumeModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .elevation_3(cx)
            .w(rems(34.))
            .flex_1()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.repository_input.clone()),
            )
            .child(
                h_flex()
                    .w_full()
                    .p_2()
                    .gap_0p5()
                    .rounded_b_sm()
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        Label::new("Clone a repository into a container volume and open it in its dev container.")
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .child(
                        Button::new("learn-more", "Learn More")
                            .label_size(LabelSize::Small)
                            .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                            .on_click(|_, _, cx| {
                                cx.open_url(
                                    "https://zed.dev/docs/dev-containers#cloning-a-repository-into-a-volume",
                                );
                            }),
                    ),
            )
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.emit(DismissEvent);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                let repository = this.repository_input.read(cx).text(cx);
                let repository = repository.trim();
                if repository.is_empty() {
                    return;
                }
                let url = repository_url(repository);
                match this.target_volume {
                    TargetVolume::New => {
                        let volume = volume_name(&url);
                        clone_repository_in_volume(
                            url,
                            volume,
                            None,
                            this.engine.clone(),
                            this.host_client.clone(),
                            window,
                            cx,
                        );
                    }
                    TargetVolume::Named => {
                        open_volume_picker(
                            this.workspace.clone(),
                            this.engine.clone(),
                            this.host_client.clone(),
                            VolumePurpose::CloneRepository(url),
                            window,
                            cx,
                        );
                    }
                }
                cx.emit(DismissEvent);
            }))
    }
}

impl EventEmitter<DismissEvent> for CloneInVolumeModal {}

impl ModalView for CloneInVolumeModal {}

/// The URL to clone, where `owner/repository` stands for a repository on
/// GitHub.
fn repository_url(repository: &str) -> String {
    let is_github_shorthand = !repository.contains([':', '@'])
        && repository
            .split('/')
            .filter(|part| !part.is_empty())
            .count()
            == 2;
    if is_github_shorthand {
        format!("https://github.com/{}", repository.trim_matches('/'))
    } else {
        repository.to_string()
    }
}

/// The name of the repository at `url`, which `git clone` names its folder
/// after.
fn repository_name(url: &str) -> &str {
    url.trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(".git")
}

/// A new volume name for the repository at `url`, after its name.
fn volume_name(url: &str) -> String {
    let mut name: String = repository_name(url)
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .skip_while(|character| !character.is_ascii_alphanumeric())
        .collect();
    if name.is_empty() {
        name.push_str("repository");
    }
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    SystemTime::now().hash(&mut hasher);
    format!("{name}-{:08x}", hasher.finish() as u32)
}

/// Whether `name` can name a volume of Docker or Podman.
fn is_valid_volume_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
}

/// Lists the volumes of the engine of the machine of the project to open one
/// in a container that mounts it.
pub(crate) fn open_explore_volume_modal(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        let engine =
            connect_to_container_engine(workspace, "Failed to list the volumes", window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let Some((engine, host_client)) = engine.await else {
                return;
            };
            cx.update(|window, cx| {
                open_volume_picker(
                    workspace,
                    engine,
                    host_client,
                    VolumePurpose::Explore,
                    window,
                    cx,
                );
            })
            .ok();
        })
        .detach();
    });
}

/// What the picked volume is for.
#[derive(Clone)]
enum VolumePurpose {
    /// Cloning the repository of this URL into it.
    CloneRepository(String),
    /// Opening it in a container that mounts it.
    Explore,
}

fn open_volume_picker(
    workspace: WeakEntity<Workspace>,
    engine: ContainerEngine,
    host_client: Option<Entity<RemoteClient>>,
    purpose: VolumePurpose,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            // The list opens before the engine answers, which takes a while
            // on a slow machine or over a connection.
            let modal = workspace
                .update_in(cx, |workspace, window, cx| {
                    let workspace_handle = cx.weak_entity();
                    workspace.toggle_modal(window, cx, {
                        let engine = engine.clone();
                        move |window, cx| {
                            VolumePickerModal::new(
                                workspace_handle,
                                purpose,
                                engine,
                                host_client,
                                window,
                                cx,
                            )
                        }
                    });
                    workspace
                        .active_modal::<VolumePickerModal>(cx)
                        .map(|modal| modal.downgrade())
                })
                .log_err()
                .flatten();
            let Some(modal) = modal else {
                return;
            };
            let volumes = cx
                .background_spawn(async move { container_volumes(&engine).await })
                .await;
            match volumes {
                Ok(volumes) => {
                    modal
                        .update_in(cx, |modal, window, cx| {
                            modal.picker.update(cx, |picker, cx| {
                                picker.delegate.volumes = volumes;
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
                        "Failed to list the volumes",
                        Some(&error.to_string()),
                        &["OK"],
                    )
                    .await
                    .ok();
                }
            }
        })
        .detach();
}

struct VolumePickerModal {
    picker: Entity<Picker<VolumePickerDelegate>>,
}

impl VolumePickerModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        purpose: VolumePurpose,
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = VolumePickerDelegate {
            modal: cx.weak_entity(),
            workspace,
            purpose,
            engine,
            host_client,
            opens_in_new_window: default_open_in_new_window(cx),
            pending_removal: None,
            confirming_removal: false,
            volumes: Vec::new(),
            matches: Vec::new(),
            loading: true,
            selected_index: 0,
            focus_handle: None,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        picker.update(cx, |picker, cx| {
            picker.delegate.focus_handle = Some(picker.focus_handle(cx));
        });
        Self { picker }
    }
}

impl Render for VolumePickerModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

impl Focusable for VolumePickerModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for VolumePickerModal {}

impl ModalView for VolumePickerModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        // Asking to confirm a removal takes the focus from the picker, which
        // would otherwise dismiss it along with the removal.
        DismissDecision::Dismiss(!self.picker.read(cx).delegate.confirming_removal)
    }
}

enum VolumeMatch {
    Existing(String),
    New(String),
}

struct VolumePickerDelegate {
    modal: WeakEntity<VolumePickerModal>,
    workspace: WeakEntity<Workspace>,
    purpose: VolumePurpose,
    engine: ContainerEngine,
    /// Keeps the connection to the machine of the engine open, when the
    /// window is not connected to it.
    host_client: Option<Entity<RemoteClient>>,
    opens_in_new_window: bool,
    /// Removing a volume, after which the list is refreshed.
    pending_removal: Option<Task<()>>,
    confirming_removal: bool,
    volumes: Vec<String>,
    matches: Vec<VolumeMatch>,
    /// Whether the engine has not answered with the volumes yet.
    loading: bool,
    selected_index: usize,
    /// The focus handle of the picker, which the footer cannot read from the
    /// picker while it renders.
    focus_handle: Option<FocusHandle>,
}

impl VolumePickerDelegate {
    fn remove_volume(
        &mut self,
        volume: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let engine = self.engine.clone();
        self.confirming_removal = true;
        self.pending_removal = Some(cx.spawn_in(window, async move |picker, cx| {
            let answer = cx.prompt(
                PromptLevel::Warning,
                &format!("Remove the volume {volume}?"),
                Some("All the files in the volume will be permanently deleted."),
                &["Remove", "Cancel"],
            );
            let confirmed = answer.await == Ok(0);
            picker
                .update_in(cx, |picker, window, cx| {
                    picker.delegate.confirming_removal = false;
                    picker.focus(window, cx);
                })
                .log_err();
            if confirmed {
                let result = cx
                    .background_spawn({
                        let volume = volume.clone();
                        async move {
                            remove_volume(&engine, &volume).await?;
                            container_volumes(&engine).await
                        }
                    })
                    .await;
                match result {
                    Ok(volumes) => {
                        picker
                            .update_in(cx, |picker, window, cx| {
                                picker.delegate.volumes = volumes;
                                picker.refresh(window, cx);
                            })
                            .log_err();
                    }
                    Err(error) => {
                        cx.prompt(
                            PromptLevel::Critical,
                            &format!("Failed to remove the volume {volume}"),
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
                    picker.delegate.pending_removal = None;
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

impl PickerDelegate for VolumePickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "container volumes"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        match self.purpose {
            VolumePurpose::CloneRepository(_) => {
                "Select a volume or enter the name of a new one…".into()
            }
            VolumePurpose::Explore => "Select a volume to explore in a container…".into(),
        }
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        if self.loading {
            return Some("Listing volumes…".into());
        }
        Some(match self.purpose {
            VolumePurpose::CloneRepository(_) if self.volumes.is_empty() => {
                "No volumes. Enter the name of a new one.".into()
            }
            VolumePurpose::CloneRepository(_) => {
                "Volume names start with a letter or a digit, and can contain letters, digits, _, . and -."
                    .into()
            }
            VolumePurpose::Explore if self.volumes.is_empty() => "No volumes".into(),
            VolumePurpose::Explore => "No matching volumes".into(),
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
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
        let (confirm_label, secondary_label) = match (&self.purpose, self.opens_in_new_window) {
            (VolumePurpose::CloneRepository(_), _) => ("Clone into Volume", None),
            (VolumePurpose::Explore, true) => {
                ("Explore in New Window", Some("Explore in This Window"))
            }
            (VolumePurpose::Explore, false) => {
                ("Explore in This Window", Some("Explore in New Window"))
            }
        };
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when_some(secondary_label, |footer, secondary_label| {
                    footer.child(
                        Button::new("confirm-secondary", secondary_label)
                            .key_binding(
                                KeyBinding::for_action_in(
                                    &menu::SecondaryConfirm,
                                    &focus_handle,
                                    cx,
                                )
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                            )
                            .on_click(|_, window, cx| {
                                window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                            }),
                    )
                })
                .child(
                    Button::new("confirm", confirm_label)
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
        // Until the volumes are known, a name cannot be told to be a new one.
        if self.loading {
            return Task::ready(());
        }
        let query = query.trim();
        let lowercase_query = query.to_lowercase();
        self.matches = self
            .volumes
            .iter()
            .filter(|volume| volume.to_lowercase().contains(&lowercase_query))
            .cloned()
            .map(VolumeMatch::Existing)
            .collect();
        let existing: HashSet<&str> = self.volumes.iter().map(String::as_str).collect();
        if matches!(self.purpose, VolumePurpose::CloneRepository(_))
            && is_valid_volume_name(query)
            && !existing.contains(query)
        {
            self.matches.push(VolumeMatch::New(query.to_string()));
        }
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(volume) = self.matches.get(self.selected_index) else {
            return;
        };
        let volume = match volume {
            VolumeMatch::Existing(volume) | VolumeMatch::New(volume) => volume.clone(),
        };
        let url = match self.purpose.clone() {
            VolumePurpose::CloneRepository(url) => url,
            VolumePurpose::Explore => {
                let engine = self.engine.clone();
                let app_state = AppState::global(cx);
                let open_options = OpenOptions {
                    requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
                    open_mode: if secondary == self.opens_in_new_window {
                        OpenMode::Activate
                    } else {
                        OpenMode::NewWindow
                    },
                    ..OpenOptions::default()
                };
                let failure_message = format!("Failed to explore the volume {volume}");
                cx.spawn_in(window, async move |_, cx| {
                    let container = cx
                        .background_spawn({
                            let engine = engine.clone();
                            async move { explore_volume(&engine, &volume).await }
                        })
                        .await
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    open_attached_container(engine, container, app_state, open_options, cx).await
                })
                .detach_and_prompt_err(
                    &failure_message,
                    window,
                    cx,
                    |error, _, _| Some(format!("{error:#}")),
                );
                self.dismissed(window, cx);
                return;
            }
        };
        let workspace = self.workspace.clone();
        let engine = self.engine.clone();
        let host_client = self.host_client.clone();
        // Replacing the modal of this picker drops the picker, so it waits
        // for the picker to be done updating.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        FolderNameModal::new(url, volume, engine, host_client, window, cx)
                    });
                })
                .ok();
        });
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let removable = match (&self.purpose, self.matches.get(ix)?) {
            (VolumePurpose::Explore, VolumeMatch::Existing(volume)) => Some(volume.clone()),
            _ => None,
        };
        let busy = self.pending_removal.is_some();
        let (icon, label) = match self.matches.get(ix)? {
            VolumeMatch::Existing(volume) => (IconName::Box, volume.clone()),
            VolumeMatch::New(volume) => (IconName::Plus, format!("Create Volume: \"{volume}\"")),
        };
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(icon).color(Color::Muted))
                .child(Label::new(label).truncate())
                .when_some(removable, |this, volume| {
                    this.end_slot(
                        IconButton::new(("remove-volume", ix), IconName::Trash)
                            .icon_size(IconSize::Small)
                            .disabled(busy)
                            .tooltip(Tooltip::text("Remove Volume"))
                            .on_click(cx.listener(move |picker, _, window, cx| {
                                cx.stop_propagation();
                                picker.delegate.remove_volume(volume.clone(), window, cx);
                            })),
                    )
                    .show_end_slot_on_hover()
                }),
        )
    }
}

/// Asks for the folder of the volume to clone the repository into, which
/// defaults to the one `git clone` creates.
struct FolderNameModal {
    url: String,
    volume: String,
    engine: ContainerEngine,
    host_client: Option<Entity<RemoteClient>>,
    folder_input: Entity<Editor>,
    error: Option<SharedString>,
}

impl FolderNameModal {
    fn new(
        url: String,
        volume: String,
        engine: ContainerEngine,
        host_client: Option<Entity<RemoteClient>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let folder_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Enter the folder name…", window, cx);
            editor.set_text(repository_name(&url), window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        window.focus(&folder_input.focus_handle(cx), cx);
        cx.subscribe(&folder_input, |this: &mut Self, _, event, cx| {
            if matches!(event, editor::EditorEvent::BufferEdited) && this.error.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        Self {
            url,
            volume,
            engine,
            host_client,
            folder_input,
            error: None,
        }
    }
}

/// Why `name` cannot name a folder of the volume, if it cannot.
fn invalid_folder_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("Enter the name of the folder.")
    } else if name == "." || name == ".." || name.contains(['/', '\\']) {
        Some("Folder names can't contain / or \\, and can't be . or ..")
    } else {
        None
    }
}

impl Focusable for FolderNameModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.folder_input.focus_handle(cx)
    }
}

impl Render for FolderNameModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (message, color) = match &self.error {
            Some(error) => (error.clone(), Color::Error),
            None => (
                format!(
                    "Folder to clone into, under /workspaces in the volume \"{}\".",
                    self.volume
                )
                .into(),
                Color::Muted,
            ),
        };
        div()
            .elevation_3(cx)
            .w(rems(34.))
            .flex_1()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.folder_input.clone()),
            )
            .child(
                div()
                    .w_full()
                    .p_2()
                    .rounded_b_sm()
                    .bg(cx.theme().colors().editor_background)
                    .child(Label::new(message).color(color).size(LabelSize::Small)),
            )
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.emit(DismissEvent);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                let folder = this.folder_input.read(cx).text(cx);
                let folder = folder.trim();
                if let Some(error) = invalid_folder_name(folder) {
                    this.error = Some(error.into());
                    cx.notify();
                    return;
                }
                clone_repository_in_volume(
                    this.url.clone(),
                    this.volume.clone(),
                    Some(folder.to_string()),
                    this.engine.clone(),
                    this.host_client.clone(),
                    window,
                    cx,
                );
                cx.emit(DismissEvent);
            }))
    }
}

impl EventEmitter<DismissEvent> for FolderNameModal {}

impl ModalView for FolderNameModal {}

/// Clones the repository at `url` into `folder` of the volume, or else into
/// the folder `git clone` creates.
fn clone_repository_in_volume(
    url: String,
    volume: String,
    folder: Option<String>,
    engine: ContainerEngine,
    host_client: Option<Entity<RemoteClient>>,
    window: &mut Window,
    cx: &mut App,
) {
    let app_state = AppState::global(cx);
    let fs = app_state.fs.clone();
    let open_options = OpenOptions {
        requesting_window: window.window_handle().downcast::<MultiWorkspace>(),
        open_mode: if default_open_in_new_window(cx) {
            OpenMode::NewWindow
        } else {
            OpenMode::Activate
        },
        ..OpenOptions::default()
    };
    window
        .spawn(cx, async move |cx| {
            let repository_directory = clone_repository_for_volume(
                engine.host.as_ref(),
                fs.as_ref(),
                &url,
                &volume,
                folder.as_deref(),
            )
            .await?;
            let opened = match &engine.host {
                Some(host) => {
                    open_remote_project(
                        host.options.connection_options(),
                        vec![repository_directory],
                        app_state,
                        open_options,
                        cx,
                    )
                    .await?
                }
                None => {
                    cx.update(|_, cx| {
                        workspace::open_paths(&[repository_directory], app_state, open_options, cx)
                    })?
                    .await?
                    .window
                }
            };
            // The project has a connection of its own by now.
            drop(host_client);
            opened.update(cx, |_, window, cx| {
                window.dispatch_action(OpenDevContainer.boxed_clone(), cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            "Failed to clone the repository",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
}
