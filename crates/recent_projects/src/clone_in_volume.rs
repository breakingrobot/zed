use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    path::PathBuf,
    time::SystemTime,
};

use editor::Editor;
use fs::RemoveOptions;
use futures::StreamExt as _;
use gpui::{
    Action as _, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Render, Window,
};
use ui::{
    ActiveTheme as _, Button, Clickable as _, Color, Icon, IconName, IconSize,
    InteractiveElement as _, IntoElement, Label, LabelCommon as _, LabelSize, ParentElement as _,
    Styled as _, StyledExt as _, div, h_flex, rems,
};
use workspace::{
    AppState, ModalView, MultiWorkspace, OpenMode, OpenOptions,
    notifications::DetachAndPromptErr as _, with_active_or_new_workspace,
};
use zed_actions::OpenDevContainer;

use crate::default_open_in_new_window;

pub(crate) fn open_clone_in_volume_modal(cx: &mut App) {
    with_active_or_new_workspace(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, CloneInVolumeModal::new);
    });
}

struct CloneInVolumeModal {
    repository_input: Entity<Editor>,
    focus_handle: FocusHandle,
}

impl CloneInVolumeModal {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let repository_input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Enter repository URL…", window, cx);
            editor
        });
        let focus_handle = repository_input.focus_handle(cx);
        window.focus(&focus_handle, cx);
        Self {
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
                clone_repository_in_volume(repository_url(repository), window, cx);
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

fn clone_repository_in_volume(url: String, window: &mut Window, cx: &mut App) {
    let app_state = AppState::global(cx);
    let fs = app_state.fs.clone();
    let volume_directory = dev_container::cloned_repositories_directory().join(volume_name(&url));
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
            fs.create_dir(&volume_directory).await?;
            let cloned = async {
                fs.git_clone(&volume_directory, &url).await?;
                let mut entries = fs.read_dir(&volume_directory).await?;
                let mut repository_directory: Option<PathBuf> = None;
                while let Some(entry) = entries.next().await {
                    let entry = entry?;
                    if fs.is_dir(&entry).await {
                        repository_directory = Some(entry);
                        break;
                    }
                }
                repository_directory.ok_or_else(|| anyhow::anyhow!("git cloned nothing"))
            }
            .await;
            let repository_directory = match cloned {
                Ok(repository_directory) => repository_directory,
                Err(error) => {
                    fs.remove_dir(
                        &volume_directory,
                        RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await
                    .ok();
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
