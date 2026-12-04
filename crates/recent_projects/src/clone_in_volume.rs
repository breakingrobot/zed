use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash as _, Hasher as _},
    path::PathBuf,
    sync::Arc,
    time::SystemTime,
};

use dev_container::{ContainerEngine, container_volumes};
use editor::Editor;
use fs::RemoveOptions;
use futures::StreamExt as _;
use gpui::{
    Action as _, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, PromptLevel, Render, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{
    ActiveTheme as _, Button, Clickable as _, Color, Icon, IconName, IconSize,
    InteractiveElement as _, IntoElement, Label, LabelCommon as _, LabelSize, ListItem,
    ListItemSpacing, ParentElement as _, Styled as _, StyledExt as _, Toggleable as _, div, h_flex,
    rems, v_flex,
};
use workspace::{
    AppState, ModalView, MultiWorkspace, OpenMode, OpenOptions, Workspace,
    notifications::DetachAndPromptErr as _, with_active_or_new_workspace,
};
use zed_actions::OpenDevContainer;

use crate::default_open_in_new_window;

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
        let workspace_handle = cx.weak_entity();
        workspace.toggle_modal(window, cx, |window, cx| {
            CloneInVolumeModal::new(target_volume, workspace_handle, window, cx)
        });
    });
}

struct CloneInVolumeModal {
    target_volume: TargetVolume,
    workspace: WeakEntity<Workspace>,
    repository_input: Entity<Editor>,
    focus_handle: FocusHandle,
}

impl CloneInVolumeModal {
    fn new(
        target_volume: TargetVolume,
        workspace: WeakEntity<Workspace>,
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
                        clone_repository_in_volume(url, volume, window, cx);
                    }
                    TargetVolume::Named => {
                        open_volume_picker(this.workspace.clone(), url, window, cx);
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

/// A new volume name for the repository at `url`, after its name.
fn volume_name(url: &str) -> String {
    let repository_name = url
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(".git");
    let mut name: String = repository_name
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

fn open_volume_picker(
    workspace: WeakEntity<Workspace>,
    url: String,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(project) = workspace
        .upgrade()
        .map(|workspace| workspace.read(cx).project().clone())
    else {
        return;
    };
    // The repository is cloned on this machine, so its volume is one of the
    // engine of this machine.
    let engine = ContainerEngine {
        host: None,
        ..ContainerEngine::from_project(project.read(cx), cx)
    };
    window
        .spawn(cx, async move |cx| {
            let volumes = cx
                .background_spawn(async move { container_volumes(&engine).await })
                .await;
            let volumes = match volumes {
                Ok(volumes) => volumes,
                Err(error) => {
                    cx.prompt(
                        PromptLevel::Critical,
                        "Failed to list the volumes",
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
                        VolumePickerModal::new(url, volumes, window, cx)
                    });
                })
                .ok();
        })
        .detach();
}

struct VolumePickerModal {
    picker: Entity<Picker<VolumePickerDelegate>>,
}

impl VolumePickerModal {
    fn new(url: String, volumes: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = VolumePickerDelegate {
            modal: cx.weak_entity(),
            url,
            matches: volumes.iter().cloned().map(VolumeMatch::Existing).collect(),
            volumes,
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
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

impl ModalView for VolumePickerModal {}

enum VolumeMatch {
    Existing(String),
    New(String),
}

struct VolumePickerDelegate {
    modal: WeakEntity<VolumePickerModal>,
    url: String,
    volumes: Vec<String>,
    matches: Vec<VolumeMatch>,
    selected_index: usize,
}

impl PickerDelegate for VolumePickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "clone in named volume"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select a volume or enter the name of a new one…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.volumes.is_empty() {
            "No volumes. Enter the name of a new one.".into()
        } else {
            "A volume name starts with a letter or a digit, followed by letters, digits, _, . or -."
                .into()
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
        if is_valid_volume_name(query) && !existing.contains(query) {
            self.matches.push(VolumeMatch::New(query.to_string()));
        }
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(volume) = self.matches.get(self.selected_index) else {
            return;
        };
        let volume = match volume {
            VolumeMatch::Existing(volume) | VolumeMatch::New(volume) => volume.clone(),
        };
        clone_repository_in_volume(self.url.clone(), volume, window, cx);
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let (icon, label) = match self.matches.get(ix)? {
            VolumeMatch::Existing(volume) => (IconName::Box, volume.clone()),
            VolumeMatch::New(volume) => (IconName::Plus, format!("Create Volume \"{volume}\"")),
        };
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(icon).color(Color::Muted))
                .child(Label::new(label)),
        )
    }
}

fn clone_repository_in_volume(url: String, volume: String, window: &mut Window, cx: &mut App) {
    let app_state = AppState::global(cx);
    let fs = app_state.fs.clone();
    let volume_directory = dev_container::cloned_repositories_directory().join(volume);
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
            let volume_existed = fs.is_dir(&volume_directory).await;
            fs.create_dir(&volume_directory).await?;
            // A named volume can hold the clones of other repositories.
            let directories_before = directories_in(fs.as_ref(), &volume_directory).await?;
            let cloned = async {
                fs.git_clone(&volume_directory, &url).await?;
                directories_in(fs.as_ref(), &volume_directory)
                    .await?
                    .into_iter()
                    .find(|directory| !directories_before.contains(directory))
                    .ok_or_else(|| anyhow::anyhow!("git cloned nothing"))
            }
            .await;
            let repository_directory = match cloned {
                Ok(repository_directory) => repository_directory,
                Err(error) => {
                    if !volume_existed {
                        fs.remove_dir(
                            &volume_directory,
                            RemoveOptions {
                                recursive: true,
                                ignore_if_not_exists: true,
                            },
                        )
                        .await
                        .ok();
                    }
                    return Err(error.context(format!("cloning {url}")));
                }
            };

            let opened = cx
                .update(|_, cx| {
                    workspace::open_paths(&[repository_directory], app_state, open_options, cx)
                })?
                .await?;
            opened.window.update(cx, |_, window, cx| {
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

async fn directories_in(
    fs: &dyn fs::Fs,
    directory: &std::path::Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut entries = fs.read_dir(directory).await?;
    let mut directories = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry?;
        if fs.is_dir(&entry).await {
            directories.push(entry);
        }
    }
    Ok(directories)
}
