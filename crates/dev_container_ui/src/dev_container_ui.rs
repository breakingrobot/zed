mod forwarded_ports;

use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Display};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::anyhow;
use dev_container::{
    DevContainerContext, DevContainerError, DevContainerFeature, DevContainerTemplate,
    FeatureOptionValues, TemplateOptions, apply_devcontainer_template, configure_features,
    configured_features, get_ghcr_features, get_ghcr_templates,
    has_default_devcontainer_configuration,
};
use gpui::{
    Action, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, RenderOnce, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use serde::Deserialize;
use ui::{
    ActiveTheme, Button, Clickable, Color, CommonAnimationExt, FluentBuilder, Headline,
    HeadlineSize, Icon, IconName, InteractiveElement, IntoElement, KeyBinding, Label, LabelCommon,
    LabelSize, ListItem, ListSeparator, ModalHeader, Navigable, NavigableEntry, ParentElement,
    Render, Styled, StyledExt, Switch, ToggleState, Toggleable, div, h_flex, rems, rems_from_px,
    v_flex,
};
use util::ResultExt;
use util::rel_path::RelPath;
use workspace::{ModalView, Workspace, with_active_or_new_workspace};

#[derive(PartialEq, Clone, Deserialize, Default, Action)]
#[action(namespace = projects)]
#[serde(deny_unknown_fields)]
struct InitializeDevContainer;

pub fn init(cx: &mut App) {
    forwarded_ports::init(cx);
    cx.on_action(|_: &InitializeDevContainer, cx| {
        with_active_or_new_workspace(cx, move |workspace, window, cx| {
            let weak_entity = cx.weak_entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                DevContainerModal::new(weak_entity, window, cx)
            });
        });
    });
}

/// Lets the user choose the Features of an existing dev container
/// configuration, and hands its changed content to `on_configured`.
pub fn configure_features_of_configuration(
    workspace: &mut Workspace,
    configuration: String,
    on_configured: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let weak_entity = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let mut modal = DevContainerModal::new(weak_entity, window, cx);
        modal.existing_configuration = Some(ExistingConfiguration {
            content: configuration,
            on_configured: Rc::new(on_configured),
        });
        modal.state = modal.query_features(None, window, cx);
        modal
    });
}

/// A configuration whose Features are being chosen, rather than the ones of a
/// configuration the wizard is about to create.
struct ExistingConfiguration {
    content: String,
    on_configured: Rc<dyn Fn(String, &mut Window, &mut App)>,
}

#[derive(Clone)]
struct TemplateEntry {
    template: DevContainerTemplate,
    options_selected: HashMap<String, String>,
    current_option_index: usize,
    current_option: Option<TemplateOptionSelection>,
    features_selected: HashSet<DevContainerFeature>,
    feature_options: FeatureOptionValues,
}

/// The choice of the options of the Features that a selection adds.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FeatureOptionsEntry {
    template_entry: Option<TemplateEntry>,
    index: Vec<DevContainerFeature>,
    selection: HashSet<DevContainerFeature>,
    /// Each option of each added Feature, in the order they are asked.
    steps: Vec<(DevContainerFeature, String, TemplateOptions)>,
    current_step: usize,
    values: FeatureOptionValues,
}

#[derive(Clone)]
struct FeatureEntry {
    feature: DevContainerFeature,
    toggle_state: ToggleState,
}

#[derive(Clone)]
struct TemplateOptionSelection {
    option_name: String,
    description: String,
    default: String,
    values: Vec<String>,
    /// Whether the values are only suggestions, which leaves the user free to
    /// type another one.
    accepts_other_values: bool,
}

impl TemplateOptionSelection {
    fn new(option_name: &str, option: &TemplateOptions) -> Self {
        let accepts_other_values = option.accepts_other_values();
        let mut values = option.possible_values();
        if accepts_other_values && !values.contains(&option.default) {
            values.insert(0, option.default.clone());
        }
        Self {
            option_name: option_name.to_string(),
            description: option.description.clone().unwrap_or_default(),
            default: option.default.clone(),
            values,
            accepts_other_values,
        }
    }
}

impl Eq for TemplateEntry {}
impl PartialEq for TemplateEntry {
    fn eq(&self, other: &Self) -> bool {
        self.template == other.template
    }
}
impl Debug for TemplateEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemplateEntry")
            .field("template", &self.template)
            .finish()
    }
}

impl Eq for FeatureEntry {}
impl PartialEq for FeatureEntry {
    fn eq(&self, other: &Self) -> bool {
        self.feature == other.feature
    }
}

impl Debug for FeatureEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeatureEntry")
            .field("feature", &self.feature)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DevContainerState {
    Initial,
    QueryingTemplates,
    TemplateQueryReturned(Result<Vec<TemplateEntry>, String>),
    QueryingFeatures(Option<TemplateEntry>),
    FeaturesQueryReturned(Option<TemplateEntry>),
    FeatureQueryFailed(String),
    ChoosingFeatureOptions(FeatureOptionsEntry),
    FeatureOptionsSpecifying(FeatureOptionsEntry),
    UserOptionsSpecifying(TemplateEntry),
    ConfirmingWriteDevContainer(TemplateEntry),
    TemplateWriteFailed(DevContainerError),
}

#[derive(Debug, Clone)]
enum DevContainerMessage {
    SearchTemplates,
    TemplatesRetrieved(Vec<DevContainerTemplate>),
    ErrorRetrievingTemplates(String),
    TemplateSelected(TemplateEntry),
    TemplateOptionsSpecified(TemplateEntry),
    TemplateOptionsCompleted(TemplateEntry),
    FeaturesRetrieved(Vec<DevContainerFeature>),
    ErrorRetrievingFeatures(String),
    FeaturesSelected(TemplateEntry),
    FeaturesPicked {
        template_entry: Option<TemplateEntry>,
        index: Vec<DevContainerFeature>,
        selection: HashSet<DevContainerFeature>,
    },
    FeatureOptionsRequested(FeatureOptionsEntry),
    FeatureSelectionCompleted(FeatureOptionsEntry),
    FeaturesConfigured {
        index: Vec<DevContainerFeature>,
        selection: HashSet<DevContainerFeature>,
        options: FeatureOptionValues,
    },
    NeedConfirmWriteDevContainer(TemplateEntry),
    ConfirmWriteDevContainer(TemplateEntry),
    FailedToWriteTemplate(DevContainerError),
    GoBack,
}

struct DevContainerModal {
    workspace: WeakEntity<Workspace>,
    picker: Option<Entity<Picker<TemplatePickerDelegate>>>,
    features_picker: Option<Entity<Picker<FeaturePickerDelegate>>>,
    option_picker: Option<Entity<Picker<OptionPickerDelegate>>>,
    existing_configuration: Option<ExistingConfiguration>,
    focus_handle: FocusHandle,
    confirm_entry: NavigableEntry,
    configure_entry: NavigableEntry,
    back_entry: NavigableEntry,
    state: DevContainerState,
}

struct TemplatePickerDelegate {
    selected_index: usize,
    placeholder_text: String,
    stateful_modal: WeakEntity<DevContainerModal>,
    candidate_templates: Vec<TemplateEntry>,
    matching_indices: Vec<usize>,
    on_confirm: Box<
        dyn FnMut(
            TemplateEntry,
            &mut DevContainerModal,
            &mut Window,
            &mut Context<DevContainerModal>,
        ),
    >,
}

impl TemplatePickerDelegate {
    fn new(
        placeholder_text: String,
        stateful_modal: WeakEntity<DevContainerModal>,
        elements: Vec<TemplateEntry>,
        on_confirm: Box<
            dyn FnMut(
                TemplateEntry,
                &mut DevContainerModal,
                &mut Window,
                &mut Context<DevContainerModal>,
            ),
        >,
    ) -> Self {
        Self {
            selected_index: 0,
            placeholder_text,
            stateful_modal,
            candidate_templates: elements,
            matching_indices: Vec::new(),
            on_confirm,
        }
    }
}

impl PickerDelegate for TemplatePickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "dev container template picker"
    }

    fn match_count(&self) -> usize {
        self.matching_indices.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<picker::Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        self.placeholder_text.clone().into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<picker::Picker<Self>>,
    ) -> gpui::Task<()> {
        self.matching_indices = self
            .candidate_templates
            .iter()
            .enumerate()
            .filter(|(_, template_entry)| {
                template_entry
                    .template
                    .id
                    .to_lowercase()
                    .contains(&query.to_lowercase())
                    || template_entry
                        .template
                        .name
                        .to_lowercase()
                        .contains(&query.to_lowercase())
            })
            .map(|(ix, _)| ix)
            .collect();

        self.selected_index = std::cmp::min(
            self.selected_index,
            self.matching_indices.len().saturating_sub(1),
        );
        Task::ready(())
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        window: &mut Window,
        cx: &mut Context<picker::Picker<Self>>,
    ) {
        let fun = &mut self.on_confirm;

        if self.matching_indices.is_empty() {
            return;
        }
        self.stateful_modal
            .update(cx, |modal, cx| {
                let Some(confirmed_entry) = self
                    .matching_indices
                    .get(self.selected_index)
                    .and_then(|ix| self.candidate_templates.get(*ix))
                else {
                    log::error!("Selected index not in range of known matches");
                    return;
                };
                fun(confirmed_entry.clone(), modal, window, cx);
            })
            .ok();
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<picker::Picker<Self>>) {
        self.stateful_modal
            .update(cx, |modal, cx| {
                modal.dismiss(&menu::Cancel, window, cx);
            })
            .ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<picker::Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let Some(template_entry) = self.candidate_templates.get(self.matching_indices[ix]) else {
            return None;
        };
        Some(
            ListItem::new("li-template-match")
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .start_slot(Icon::new(IconName::Box))
                .toggle_state(selected)
                .child(Label::new(template_entry.template.name.clone()))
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
                    Button::new("run-action", "Continue")
                        .key_binding(
                            KeyBinding::for_action(&menu::Confirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .into_any_element(),
        )
    }
}

struct OptionPickerDelegate {
    selected_index: usize,
    stateful_modal: WeakEntity<DevContainerModal>,
    placeholder_text: String,
    option: TemplateOptionSelection,
    matching_values: Vec<String>,
    on_confirm: Box<
        dyn FnMut(String, &mut DevContainerModal, &mut Window, &mut Context<DevContainerModal>),
    >,
}

impl OptionPickerDelegate {
    fn new(
        stateful_modal: WeakEntity<DevContainerModal>,
        placeholder_text: String,
        option: TemplateOptionSelection,
        on_confirm: Box<
            dyn FnMut(String, &mut DevContainerModal, &mut Window, &mut Context<DevContainerModal>),
        >,
    ) -> Self {
        Self {
            // Confirming each step without choosing keeps the defaults.
            selected_index: option
                .values
                .iter()
                .position(|value| *value == option.default)
                .unwrap_or(0),
            stateful_modal,
            placeholder_text,
            matching_values: option.values.clone(),
            option,
            on_confirm,
        }
    }

    fn for_template_option(
        stateful_modal: WeakEntity<DevContainerModal>,
        template_entry: TemplateEntry,
        option: TemplateOptionSelection,
    ) -> Self {
        let placeholder_text = if option.description.is_empty() {
            format!("Template Option: {}", option.option_name)
        } else {
            option.description.clone()
        };
        let option_name = option.option_name.clone();
        Self::new(
            stateful_modal,
            placeholder_text,
            option,
            Box::new(move |value, modal, window, cx| {
                let mut template_entry = template_entry.clone();
                template_entry
                    .options_selected
                    .insert(option_name.clone(), value);
                modal.accept_message(
                    DevContainerMessage::TemplateOptionsSpecified(template_entry),
                    window,
                    cx,
                );
            }),
        )
    }

    fn for_feature_option(
        stateful_modal: WeakEntity<DevContainerModal>,
        entry: FeatureOptionsEntry,
        feature: DevContainerFeature,
        option: TemplateOptionSelection,
    ) -> Self {
        let placeholder_text = if option.description.is_empty() {
            format!("{}: {}", feature.name, option.option_name)
        } else {
            format!("{}: {}", feature.name, option.description)
        };
        let option_name = option.option_name.clone();
        Self::new(
            stateful_modal,
            placeholder_text,
            option,
            Box::new(move |value, modal, window, cx| {
                let mut entry = entry.clone();
                entry
                    .values
                    .entry(feature.clone())
                    .or_default()
                    .insert(option_name.clone(), value);
                entry.current_step += 1;
                modal.accept_message(
                    DevContainerMessage::FeatureOptionsRequested(entry),
                    window,
                    cx,
                );
            }),
        )
    }
}

impl PickerDelegate for OptionPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "dev container template option picker"
    }

    fn match_count(&self) -> usize {
        self.matching_values.len()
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
        self.placeholder_text.clone().into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim();
        let lowercase_query = query.to_lowercase();
        self.matching_values = self
            .option
            .values
            .iter()
            .filter(|value| value.to_lowercase().contains(&lowercase_query))
            .cloned()
            .collect();
        // Listed after the suggestions, so that Enter on a partial query
        // still chooses the suggestion it filters to.
        if self.option.accepts_other_values
            && !query.is_empty()
            && !self.option.values.iter().any(|value| value == query)
        {
            self.matching_values.push(query.to_string());
        }
        self.selected_index = std::cmp::min(
            self.selected_index,
            self.matching_values.len().saturating_sub(1),
        );
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(value) = self.matching_values.get(self.selected_index).cloned() else {
            return;
        };
        self.stateful_modal
            .update(cx, |modal, cx| (self.on_confirm)(value, modal, window, cx))
            .ok();
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.stateful_modal
            .update(cx, |modal, cx| {
                modal.dismiss(&menu::Cancel, window, cx);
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
        let value = self.matching_values.get(ix)?;
        let note = if *value == self.option.default {
            Some("Default")
        } else if !self.option.values.contains(value) {
            Some("Custom Value")
        } else {
            None
        };
        Some(
            ListItem::new(("li-template-option", ix))
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(value.clone()))
                .when_some(note, |item, note| {
                    item.end_slot(Label::new(note).size(LabelSize::Small).color(Color::Muted))
                })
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
                    Button::new("run-action", "Continue")
                        .key_binding(
                            KeyBinding::for_action(&menu::Confirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .child(Button::new("go-back", "Go Back").on_click({
                    let stateful_modal = self.stateful_modal.clone();
                    move |_, window, cx| {
                        stateful_modal
                            .update(cx, |modal, cx| {
                                modal.accept_message(DevContainerMessage::GoBack, window, cx);
                            })
                            .ok();
                    }
                }))
                .into_any_element(),
        )
    }
}

struct FeaturePickerDelegate {
    selected_index: usize,
    placeholder_text: String,
    stateful_modal: WeakEntity<DevContainerModal>,
    candidate_features: Vec<FeatureEntry>,
    matching_indices: Vec<usize>,
    on_confirm: Box<
        dyn FnMut(
            HashSet<DevContainerFeature>,
            &mut DevContainerModal,
            &mut Window,
            &mut Context<DevContainerModal>,
        ),
    >,
}

impl FeaturePickerDelegate {
    fn new(
        placeholder_text: String,
        stateful_modal: WeakEntity<DevContainerModal>,
        candidate_features: Vec<FeatureEntry>,
        on_confirm: Box<
            dyn FnMut(
                HashSet<DevContainerFeature>,
                &mut DevContainerModal,
                &mut Window,
                &mut Context<DevContainerModal>,
            ),
        >,
    ) -> Self {
        Self {
            selected_index: 0,
            placeholder_text,
            stateful_modal,
            candidate_features,
            matching_indices: Vec::new(),
            on_confirm,
        }
    }
}

impl PickerDelegate for FeaturePickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "dev container feature picker"
    }

    fn match_count(&self) -> usize {
        self.matching_indices.len()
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
        self.placeholder_text.clone().into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.matching_indices = self
            .candidate_features
            .iter()
            .enumerate()
            .filter(|(_, feature_entry)| {
                feature_entry
                    .feature
                    .id
                    .to_lowercase()
                    .contains(&query.to_lowercase())
                    || feature_entry
                        .feature
                        .name
                        .to_lowercase()
                        .contains(&query.to_lowercase())
            })
            .map(|(ix, _)| ix)
            .collect();
        self.selected_index = std::cmp::min(
            self.selected_index,
            self.matching_indices.len().saturating_sub(1),
        );
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if secondary {
            let selection = self
                .candidate_features
                .iter()
                .filter(|entry| entry.toggle_state == ToggleState::Selected)
                .map(|entry| entry.feature.clone())
                .collect();
            self.stateful_modal
                .update(cx, |modal, cx| {
                    (self.on_confirm)(selection, modal, window, cx)
                })
                .ok();
        } else {
            if self.matching_indices.is_empty() {
                return;
            }
            let Some(current) = self
                .matching_indices
                .get(self.selected_index)
                .and_then(|ix| self.candidate_features.get_mut(*ix))
            else {
                log::error!("Selected index not in range of matches");
                return;
            };
            current.toggle_state = match current.toggle_state {
                ToggleState::Selected => ToggleState::Unselected,
                _ => ToggleState::Selected,
            };
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.stateful_modal
            .update(cx, |modal, cx| {
                modal.dismiss(&menu::Cancel, window, cx);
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
        let feature_entry = self.candidate_features[self.matching_indices[ix]].clone();

        Some(
            ListItem::new("li-what")
                .inset(true)
                .toggle_state(selected)
                .start_slot(Switch::new(
                    feature_entry.feature.id.clone(),
                    feature_entry.toggle_state,
                ))
                .child(Label::new(feature_entry.feature.name))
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
                    Button::new("run-action", "Select Feature")
                        .key_binding(
                            KeyBinding::for_action(&menu::Confirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .child(
                    Button::new("run-action-secondary", "Confirm Selections")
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

impl DevContainerModal {
    fn new(workspace: WeakEntity<Workspace>, _window: &mut Window, cx: &mut App) -> Self {
        DevContainerModal {
            workspace,
            picker: None,
            features_picker: None,
            option_picker: None,
            existing_configuration: None,
            state: DevContainerState::Initial,
            focus_handle: cx.focus_handle(),
            confirm_entry: NavigableEntry::focusable(cx),
            configure_entry: NavigableEntry::focusable(cx),
            back_entry: NavigableEntry::focusable(cx),
        }
    }

    fn render_initial(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut view = Navigable::new(
            div()
                .p_1()
                .child(
                    div().track_focus(&self.focus_handle).child(
                        ModalHeader::new().child(
                            Headline::new("Create Dev Container").size(HeadlineSize::XSmall),
                        ),
                    ),
                )
                .child(ListSeparator)
                .child(
                    div()
                        .track_focus(&self.confirm_entry.focus_handle)
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.accept_message(DevContainerMessage::SearchTemplates, window, cx);
                        }))
                        .child(
                            ListItem::new("li-search-containers")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(
                                    Icon::new(IconName::MagnifyingGlass).color(Color::Muted),
                                )
                                .toggle_state(
                                    self.confirm_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.accept_message(
                                        DevContainerMessage::SearchTemplates,
                                        window,
                                        cx,
                                    );
                                    cx.notify();
                                }))
                                .child(Label::new("Search for Dev Container Templates")),
                        ),
                )
                .into_any_element(),
        );
        view = view.entry(self.confirm_entry.clone());
        view.render(window, cx).into_any_element()
    }

    fn render_error(
        &self,
        error_title: String,
        error: impl Display,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .p_1()
            .child(div().track_focus(&self.focus_handle).child(
                ModalHeader::new().child(Headline::new(error_title).size(HeadlineSize::XSmall)),
            ))
            .child(ListSeparator)
            .child(
                v_flex()
                    .child(Label::new(format!("{}", error)))
                    .whitespace_normal(),
            )
            .into_any_element()
    }

    fn render_retrieved_templates(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(picker) = &self.picker {
            let picker_element = div()
                .track_focus(&self.focus_handle(cx))
                .child(picker.clone().into_any_element())
                .into_any_element();
            picker.focus_handle(cx).focus(window, cx);
            picker_element
        } else {
            div().into_any_element()
        }
    }

    fn render_user_options_specifying(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(picker) = &self.option_picker {
            let picker_element = div()
                .track_focus(&self.focus_handle(cx))
                .child(picker.clone().into_any_element())
                .into_any_element();
            picker.focus_handle(cx).focus(window, cx);
            picker_element
        } else {
            div().into_any_element()
        }
    }

    fn render_features_query_returned(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(picker) = &self.features_picker {
            let picker_element = div()
                .track_focus(&self.focus_handle(cx))
                .child(picker.clone().into_any_element())
                .into_any_element();
            picker.focus_handle(cx).focus(window, cx);
            picker_element
        } else {
            div().into_any_element()
        }
    }

    fn render_confirming_write_dev_container(
        &self,
        template_entry: TemplateEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Navigable::new(
            div()
                .child(
                    div().track_focus(&self.focus_handle).child(
                        ModalHeader::new()
                            .icon(Icon::new(IconName::Warning).color(Color::Warning))
                            .child(
                                Headline::new("Overwrite Existing Configuration?")
                                    .size(HeadlineSize::XSmall),
                            ),
                    ),
                )
                .child(
                    div()
                        .track_focus(&self.confirm_entry.focus_handle)
                        .on_action({
                            let template = template_entry.clone();
                            cx.listener(move |this, _: &menu::Confirm, window, cx| {
                                this.accept_message(
                                    DevContainerMessage::ConfirmWriteDevContainer(template.clone()),
                                    window,
                                    cx,
                                );
                            })
                        })
                        .child(
                            ListItem::new("li-search-containers")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Check).color(Color::Muted))
                                .toggle_state(
                                    self.confirm_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.accept_message(
                                        DevContainerMessage::ConfirmWriteDevContainer(
                                            template_entry.clone(),
                                        ),
                                        window,
                                        cx,
                                    );
                                    cx.notify();
                                }))
                                .child(Label::new("Overwrite")),
                        ),
                )
                .child(
                    div()
                        .track_focus(&self.back_entry.focus_handle)
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.dismiss(&menu::Cancel, window, cx);
                        }))
                        .child(
                            ListItem::new("li-goback")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::XCircle).color(Color::Muted))
                                .toggle_state(
                                    self.back_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss(&menu::Cancel, window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new("Cancel")),
                        ),
                )
                .into_any_element(),
        )
        .entry(self.confirm_entry.clone())
        .entry(self.back_entry.clone())
        .render(window, cx)
        .into_any_element()
    }

    fn render_choosing_feature_options(
        &self,
        entry: FeatureOptionsEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let keep_defaults = DevContainerMessage::FeatureSelectionCompleted(entry.clone());
        let configure_options = DevContainerMessage::FeatureOptionsRequested(entry);
        Navigable::new(
            div()
                .child(
                    div()
                        .track_focus(&self.focus_handle)
                        .child(
                            ModalHeader::new().child(
                                Headline::new("Options of the Added Features")
                                    .size(HeadlineSize::XSmall),
                            ),
                        ),
                )
                .child(ListSeparator)
                .child(
                    div()
                        .track_focus(&self.confirm_entry.focus_handle)
                        .on_action({
                            let keep_defaults = keep_defaults.clone();
                            cx.listener(move |this, _: &menu::Confirm, window, cx| {
                                this.accept_message(keep_defaults.clone(), window, cx);
                            })
                        })
                        .child(
                            ListItem::new("li-keep-defaults")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Check).color(Color::Muted))
                                .toggle_state(
                                    self.confirm_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.accept_message(keep_defaults.clone(), window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new("Keep Defaults")),
                        ),
                )
                .child(
                    div()
                        .track_focus(&self.configure_entry.focus_handle)
                        .on_action({
                            let configure_options = configure_options.clone();
                            cx.listener(move |this, _: &menu::Confirm, window, cx| {
                                this.accept_message(configure_options.clone(), window, cx);
                            })
                        })
                        .child(
                            ListItem::new("li-configure-options")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Settings).color(Color::Muted))
                                .toggle_state(
                                    self.configure_entry
                                        .focus_handle
                                        .contains_focused(window, cx),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.accept_message(configure_options.clone(), window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new("Configure Options")),
                        ),
                )
                .child(ListSeparator)
                .child(
                    div()
                        .track_focus(&self.back_entry.focus_handle)
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.accept_message(DevContainerMessage::GoBack, window, cx);
                        }))
                        .child(
                            ListItem::new("li-goback")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Pencil).color(Color::Muted))
                                .toggle_state(
                                    self.back_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.accept_message(DevContainerMessage::GoBack, window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new("Go Back")),
                        ),
                )
                .into_any_element(),
        )
        .entry(self.confirm_entry.clone())
        .entry(self.configure_entry.clone())
        .entry(self.back_entry.clone())
        .render(window, cx)
        .into_any_element()
    }

    fn render_querying_templates(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        Navigable::new(
            div()
                .child(
                    div().track_focus(&self.focus_handle).child(
                        ModalHeader::new().child(
                            Headline::new("Create Dev Container").size(HeadlineSize::XSmall),
                        ),
                    ),
                )
                .child(ListSeparator)
                .child(
                    div().child(
                        ListItem::new("li-querying")
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(
                                Icon::new(IconName::ArrowCircle)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            )
                            .child(Label::new("Querying template registry...")),
                    ),
                )
                .child(ListSeparator)
                .child(
                    div()
                        .track_focus(&self.back_entry.focus_handle)
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.accept_message(DevContainerMessage::GoBack, window, cx);
                        }))
                        .child(
                            ListItem::new("li-goback")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Pencil).color(Color::Muted))
                                .toggle_state(
                                    self.back_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.accept_message(DevContainerMessage::GoBack, window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new("Go Back")),
                        ),
                )
                .into_any_element(),
        )
        .entry(self.back_entry.clone())
        .render(window, cx)
        .into_any_element()
    }
    fn render_querying_features(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (headline, back_label) = if self.existing_configuration.is_some() {
            ("Configure Dev Container Features", "Cancel")
        } else {
            ("Create Dev Container", "Go Back")
        };
        Navigable::new(
            div()
                .child(div().track_focus(&self.focus_handle).child(
                    ModalHeader::new().child(Headline::new(headline).size(HeadlineSize::XSmall)),
                ))
                .child(ListSeparator)
                .child(
                    div().child(
                        ListItem::new("li-querying")
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(
                                Icon::new(IconName::ArrowCircle)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            )
                            .child(Label::new("Querying features...")),
                    ),
                )
                .child(ListSeparator)
                .child(
                    div()
                        .track_focus(&self.back_entry.focus_handle)
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.accept_message(DevContainerMessage::GoBack, window, cx);
                        }))
                        .child(
                            ListItem::new("li-goback")
                                .inset(true)
                                .spacing(ui::ListItemSpacing::Sparse)
                                .start_slot(Icon::new(IconName::Pencil).color(Color::Muted))
                                .toggle_state(
                                    self.back_entry.focus_handle.contains_focused(window, cx),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.accept_message(DevContainerMessage::GoBack, window, cx);
                                    cx.notify();
                                }))
                                .child(Label::new(back_label)),
                        ),
                )
                .into_any_element(),
        )
        .entry(self.back_entry.clone())
        .render(window, cx)
        .into_any_element()
    }
}

impl StatefulModal for DevContainerModal {
    type State = DevContainerState;
    type Message = DevContainerMessage;

    fn state(&self) -> Self::State {
        self.state.clone()
    }

    fn render_for_state(
        &self,
        state: Self::State,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match state {
            DevContainerState::Initial => self.render_initial(window, cx),
            DevContainerState::QueryingTemplates => self.render_querying_templates(window, cx),
            DevContainerState::TemplateQueryReturned(Ok(_)) => {
                self.render_retrieved_templates(window, cx)
            }
            DevContainerState::UserOptionsSpecifying(_)
            | DevContainerState::FeatureOptionsSpecifying(_) => {
                self.render_user_options_specifying(window, cx)
            }
            DevContainerState::ChoosingFeatureOptions(entry) => {
                self.render_choosing_feature_options(entry, window, cx)
            }
            DevContainerState::QueryingFeatures(_) => self.render_querying_features(window, cx),
            DevContainerState::FeaturesQueryReturned(_) => {
                self.render_features_query_returned(window, cx)
            }
            DevContainerState::ConfirmingWriteDevContainer(template_entry) => {
                self.render_confirming_write_dev_container(template_entry, window, cx)
            }
            DevContainerState::TemplateWriteFailed(dev_container_error) => self.render_error(
                "Error Creating Dev Container Definition".to_string(),
                dev_container_error,
                window,
                cx,
            ),
            DevContainerState::TemplateQueryReturned(Err(e)) => {
                self.render_error("Error Retrieving Templates".to_string(), e, window, cx)
            }
            DevContainerState::FeatureQueryFailed(error) => {
                self.render_error("Error Retrieving Features".to_string(), error, window, cx)
            }
        }
    }

    fn accept_message(
        &mut self,
        message: Self::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_state = match message {
            DevContainerMessage::SearchTemplates => {
                cx.spawn_in(window, async move |this, cx| {
                    let Ok(client) = cx.update(|_, cx| cx.http_client()) else {
                        return;
                    };
                    match get_ghcr_templates(client).await {
                        Ok(templates) => {
                            let message =
                                DevContainerMessage::TemplatesRetrieved(templates.templates);
                            this.update_in(cx, |this, window, cx| {
                                this.accept_message(message, window, cx);
                            })
                            .ok();
                        }
                        Err(e) => {
                            let message = DevContainerMessage::ErrorRetrievingTemplates(e);
                            this.update_in(cx, |this, window, cx| {
                                this.accept_message(message, window, cx);
                            })
                            .ok();
                        }
                    }
                })
                .detach();
                Some(DevContainerState::QueryingTemplates)
            }
            DevContainerMessage::ErrorRetrievingTemplates(message) => {
                Some(DevContainerState::TemplateQueryReturned(Err(message)))
            }
            DevContainerMessage::GoBack
                if matches!(self.state, DevContainerState::ChoosingFeatureOptions(_)) =>
            {
                match &self.state {
                    // The picker of the Features still has what was selected.
                    DevContainerState::ChoosingFeatureOptions(entry) => Some(
                        DevContainerState::FeaturesQueryReturned(entry.template_entry.clone()),
                    ),
                    _ => None,
                }
            }
            DevContainerMessage::GoBack
                if matches!(self.state, DevContainerState::FeatureOptionsSpecifying(_)) =>
            {
                let DevContainerState::FeatureOptionsSpecifying(entry) = &self.state else {
                    return;
                };
                let mut entry = entry.clone();
                if entry.current_step == 0 {
                    entry.values.clear();
                    Some(DevContainerState::ChoosingFeatureOptions(entry))
                } else {
                    entry.current_step -= 1;
                    return self.accept_message(
                        DevContainerMessage::FeatureOptionsRequested(entry),
                        window,
                        cx,
                    );
                }
            }
            DevContainerMessage::GoBack if self.existing_configuration.is_some() => {
                cx.emit(DismissEvent);
                None
            }
            DevContainerMessage::GoBack => match &self.state {
                DevContainerState::Initial => Some(DevContainerState::Initial),
                DevContainerState::QueryingTemplates => Some(DevContainerState::Initial),
                DevContainerState::UserOptionsSpecifying(template_entry) => {
                    if template_entry.current_option_index <= 1 {
                        self.accept_message(DevContainerMessage::SearchTemplates, window, cx);
                    } else {
                        let mut template_entry = template_entry.clone();
                        template_entry.current_option_index =
                            template_entry.current_option_index.saturating_sub(2);
                        self.accept_message(
                            DevContainerMessage::TemplateOptionsSpecified(template_entry),
                            window,
                            cx,
                        );
                    }
                    None
                }
                _ => Some(DevContainerState::Initial),
            },
            DevContainerMessage::TemplatesRetrieved(items) => {
                let items = items
                    .into_iter()
                    .map(|item| TemplateEntry {
                        template: item,
                        options_selected: HashMap::new(),
                        current_option_index: 0,
                        current_option: None,
                        features_selected: HashSet::new(),
                        feature_options: HashMap::new(),
                    })
                    .collect::<Vec<TemplateEntry>>();
                if self.state == DevContainerState::QueryingTemplates {
                    let delegate = TemplatePickerDelegate::new(
                        "Select a template".to_string(),
                        cx.weak_entity(),
                        items.clone(),
                        Box::new(|entry, this, window, cx| {
                            this.accept_message(
                                DevContainerMessage::TemplateSelected(entry),
                                window,
                                cx,
                            );
                        }),
                    );

                    let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded());
                    self.picker = Some(picker);
                    Some(DevContainerState::TemplateQueryReturned(Ok(items)))
                } else {
                    None
                }
            }
            DevContainerMessage::TemplateSelected(mut template_entry) => {
                let Some(options) = template_entry.template.clone().options else {
                    return self.accept_message(
                        DevContainerMessage::TemplateOptionsCompleted(template_entry),
                        window,
                        cx,
                    );
                };

                let options = options
                    .iter()
                    .collect::<Vec<(&String, &TemplateOptions)>>()
                    .clone();

                let Some((first_option_name, first_option)) =
                    options.get(template_entry.current_option_index)
                else {
                    return self.accept_message(
                        DevContainerMessage::TemplateOptionsCompleted(template_entry),
                        window,
                        cx,
                    );
                };

                let option = TemplateOptionSelection::new(first_option_name, first_option);
                template_entry.current_option_index += 1;
                template_entry.current_option = Some(option.clone());
                let delegate = OptionPickerDelegate::for_template_option(
                    cx.weak_entity(),
                    template_entry.clone(),
                    option,
                );
                self.option_picker =
                    Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));

                Some(DevContainerState::UserOptionsSpecifying(template_entry))
            }
            DevContainerMessage::TemplateOptionsSpecified(mut template_entry) => {
                let Some(options) = template_entry.template.clone().options else {
                    return self.accept_message(
                        DevContainerMessage::TemplateOptionsCompleted(template_entry),
                        window,
                        cx,
                    );
                };

                let options = options
                    .iter()
                    .collect::<Vec<(&String, &TemplateOptions)>>()
                    .clone();

                let Some((next_option_name, next_option)) =
                    options.get(template_entry.current_option_index)
                else {
                    return self.accept_message(
                        DevContainerMessage::TemplateOptionsCompleted(template_entry),
                        window,
                        cx,
                    );
                };

                let option = TemplateOptionSelection::new(next_option_name, next_option);
                template_entry.current_option_index += 1;
                template_entry.current_option = Some(option.clone());
                let delegate = OptionPickerDelegate::for_template_option(
                    cx.weak_entity(),
                    template_entry.clone(),
                    option,
                );
                self.option_picker =
                    Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));

                Some(DevContainerState::UserOptionsSpecifying(template_entry))
            }
            DevContainerMessage::TemplateOptionsCompleted(template_entry) => {
                Some(self.query_features(Some(template_entry), window, cx))
            }
            DevContainerMessage::FeaturesRetrieved(features) => {
                if let DevContainerState::QueryingFeatures(template_entry) = self.state.clone() {
                    let configured = self
                        .existing_configuration
                        .as_ref()
                        .map(|existing| configured_features(&existing.content, &features))
                        .unwrap_or_default();
                    let mut entries = features
                        .iter()
                        .map(|feature| FeatureEntry {
                            feature: feature.clone(),
                            toggle_state: if configured.contains(feature) {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        })
                        .collect::<Vec<FeatureEntry>>();
                    entries.sort_by_key(|entry| entry.toggle_state != ToggleState::Selected);
                    let placeholder_text = if template_entry.is_some() {
                        "Select features to add"
                    } else {
                        "Select the features of this dev container"
                    };
                    let delegate = FeaturePickerDelegate::new(
                        placeholder_text.to_string(),
                        cx.weak_entity(),
                        entries,
                        Box::new({
                            let template_entry = template_entry.clone();
                            move |selection, this, window, cx| {
                                this.accept_message(
                                    DevContainerMessage::FeaturesPicked {
                                        template_entry: template_entry.clone(),
                                        index: features.clone(),
                                        selection,
                                    },
                                    window,
                                    cx,
                                );
                            }
                        }),
                    );

                    let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded());
                    self.features_picker = Some(picker);
                    Some(DevContainerState::FeaturesQueryReturned(template_entry))
                } else {
                    None
                }
            }
            DevContainerMessage::ErrorRetrievingFeatures(message) => {
                if matches!(self.state, DevContainerState::QueryingFeatures(_)) {
                    Some(DevContainerState::FeatureQueryFailed(message))
                } else {
                    None
                }
            }
            DevContainerMessage::FeaturesSelected(template_entry) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    dispatch_apply_templates(template_entry, workspace, window, true, cx);
                }

                None
            }
            DevContainerMessage::FeaturesPicked {
                template_entry,
                index,
                selection,
            } => {
                let configured = self
                    .existing_configuration
                    .as_ref()
                    .map(|existing| configured_features(&existing.content, &index))
                    .unwrap_or_default();
                let steps = index
                    .iter()
                    .filter(|feature| selection.contains(feature) && !configured.contains(feature))
                    .flat_map(|feature| {
                        feature
                            .options
                            .iter()
                            .map(|(name, option)| (feature.clone(), name.clone(), option.clone()))
                    })
                    .collect::<Vec<_>>();
                let entry = FeatureOptionsEntry {
                    template_entry,
                    index,
                    selection,
                    steps,
                    current_step: 0,
                    values: HashMap::new(),
                };
                if entry.steps.is_empty() {
                    return self.accept_message(
                        DevContainerMessage::FeatureSelectionCompleted(entry),
                        window,
                        cx,
                    );
                }
                Some(DevContainerState::ChoosingFeatureOptions(entry))
            }
            DevContainerMessage::FeatureOptionsRequested(entry) => {
                let Some((feature, option_name, option)) =
                    entry.steps.get(entry.current_step).cloned()
                else {
                    return self.accept_message(
                        DevContainerMessage::FeatureSelectionCompleted(entry),
                        window,
                        cx,
                    );
                };
                let delegate = OptionPickerDelegate::for_feature_option(
                    cx.weak_entity(),
                    entry.clone(),
                    feature,
                    TemplateOptionSelection::new(&option_name, &option),
                );
                self.option_picker =
                    Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));
                Some(DevContainerState::FeatureOptionsSpecifying(entry))
            }
            DevContainerMessage::FeatureSelectionCompleted(entry) => {
                let message = match entry.template_entry {
                    Some(mut template_entry) => {
                        template_entry.features_selected = entry.selection;
                        template_entry.feature_options = entry.values;
                        DevContainerMessage::FeaturesSelected(template_entry)
                    }
                    None => DevContainerMessage::FeaturesConfigured {
                        index: entry.index,
                        selection: entry.selection,
                        options: entry.values,
                    },
                };
                return self.accept_message(message, window, cx);
            }
            DevContainerMessage::FeaturesConfigured {
                index,
                selection,
                options,
            } => {
                if let Some(existing) = &self.existing_configuration {
                    let content =
                        configure_features(&existing.content, &index, &selection, &options);
                    if content != existing.content {
                        (existing.on_configured)(content, window, cx);
                    }
                }
                cx.emit(DismissEvent);
                None
            }
            DevContainerMessage::NeedConfirmWriteDevContainer(template_entry) => Some(
                DevContainerState::ConfirmingWriteDevContainer(template_entry),
            ),
            DevContainerMessage::ConfirmWriteDevContainer(template_entry) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    dispatch_apply_templates(template_entry, workspace, window, false, cx);
                }
                None
            }
            DevContainerMessage::FailedToWriteTemplate(error) => {
                Some(DevContainerState::TemplateWriteFailed(error))
            }
        };
        if let Some(state) = new_state {
            self.state = state;
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }
}
impl EventEmitter<DismissEvent> for DevContainerModal {}
impl Focusable for DevContainerModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
impl ModalView for DevContainerModal {}

impl DevContainerModal {
    fn query_features(
        &mut self,
        template_entry: Option<TemplateEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DevContainerState {
        cx.spawn_in(window, async move |this, cx| {
            let Ok(client) = cx.update(|_, cx| cx.http_client()) else {
                return;
            };
            let message = match get_ghcr_features(client).await {
                Ok(features) => DevContainerMessage::FeaturesRetrieved(features.features),
                Err(error) => DevContainerMessage::ErrorRetrievingFeatures(error),
            };
            this.update_in(cx, |this, window, cx| {
                this.accept_message(message, window, cx);
            })
            .ok();
        })
        .detach();
        DevContainerState::QueryingFeatures(template_entry)
    }

    /// The entry that the keyboard acts on when a step is shown, for the
    /// steps that are made of entries.
    fn first_entry_of_step(&self) -> Option<FocusHandle> {
        match &self.state {
            DevContainerState::Initial | DevContainerState::ChoosingFeatureOptions(_) => {
                Some(self.confirm_entry.focus_handle.clone())
            }
            // Enter must not overwrite a configuration by default.
            DevContainerState::ConfirmingWriteDevContainer(_) => {
                Some(self.back_entry.focus_handle.clone())
            }
            _ => None,
        }
    }
}

impl Render for DevContainerModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The modal gets the focus when it opens and when its step changes,
        // which leaves Enter and the arrows without an entry to act on.
        if self.focus_handle.is_focused(window)
            && let Some(first_entry) = self.first_entry_of_step()
        {
            first_entry.focus(window, cx);
        }
        self.render_inner(window, cx)
    }
}

trait StatefulModal: ModalView + EventEmitter<DismissEvent> + Render {
    type State;
    type Message;

    fn state(&self) -> Self::State;

    fn render_for_state(
        &self,
        state: Self::State,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement;

    fn accept_message(
        &mut self,
        message: Self::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    );

    fn dismiss(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn render_inner(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let element = self.render_for_state(self.state(), window, cx);
        div()
            .elevation_3(cx)
            .w(rems(34.))
            .key_context("ContainerModal")
            .on_action(cx.listener(Self::dismiss))
            .child(element)
    }
}

fn dispatch_apply_templates(
    template_entry: TemplateEntry,
    workspace: Entity<Workspace>,
    window: &mut Window,
    check_for_existing: bool,
    cx: &mut Context<DevContainerModal>,
) {
    cx.spawn_in(window, async move |this, cx| {
        let Some((tree_id, context)) = workspace.update(cx, |workspace, cx| {
            let worktree = workspace
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .find_map(|tree| {
                    tree.read(cx)
                        .root_entry()?
                        .is_dir()
                        .then_some(tree.read(cx))
                });
            let tree_id = worktree.map(|w| w.id())?;
            let context = DevContainerContext::from_project(workspace.project().read(cx), cx)?;
            Some((tree_id, context))
        }) else {
            return;
        };

        let environment = context.environment(cx).await;

        {
            if check_for_existing
                && has_default_devcontainer_configuration(&context, environment).await
            {
                this.update_in(cx, |this, window, cx| {
                    this.accept_message(
                        DevContainerMessage::NeedConfirmWriteDevContainer(template_entry),
                        window,
                        cx,
                    );
                })
                .ok();
                return;
            }

            let worktree = workspace.read_with(cx, |workspace, cx| {
                workspace.project().read(cx).worktree_for_id(tree_id, cx)
            });

            let files = match apply_devcontainer_template(
                worktree.unwrap(),
                &template_entry.template,
                &template_entry.options_selected,
                &template_entry.features_selected,
                &template_entry.feature_options,
                &context,
                cx,
            )
            .await
            {
                Ok(files) => files,
                Err(e) => {
                    this.update_in(cx, |this, window, cx| {
                        this.accept_message(
                            DevContainerMessage::FailedToWriteTemplate(
                                DevContainerError::DevContainerTemplateApplyFailed(e.to_string()),
                            ),
                            window,
                            cx,
                        );
                    })
                    .ok();
                    return;
                }
            };

            if files.project_files.contains(&Arc::from(
                RelPath::from_unix_str(".devcontainer/devcontainer.json").unwrap(),
            )) {
                let Some(workspace_task) = workspace
                    .update_in(cx, |workspace, window, cx| {
                        let Ok(path) = RelPath::from_unix_str(".devcontainer/devcontainer.json")
                        else {
                            return Task::ready(Err(anyhow!(
                                "Couldn't create path for .devcontainer/devcontainer.json"
                            )));
                        };
                        workspace.open_path((tree_id, path), None, true, window, cx)
                    })
                    .ok()
                else {
                    return;
                };

                workspace_task.await.log_err();
            }
            this.update_in(cx, |this, window, cx| {
                this.dismiss(&menu::Cancel, window, cx);
            })
            .ok();
        }
    })
    .detach();
}
