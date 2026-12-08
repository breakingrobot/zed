use std::sync::Arc;

use futures::StreamExt as _;
use gpui::{
    Action, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, SharedString, Task, TaskExt as _, WeakEntity, Window, div,
};
use picker::{Picker, PickerDelegate};
use remote::{ForwardedPort, RemoteConnection, RemoteConnectionOptions};
use ui::{ActiveTheme, ButtonCommon};
use ui::{
    Button, Clickable, Color, FluentBuilder, Icon, IconButton, IconName, IconSize, IntoElement,
    KeyBinding, Label, LabelCommon, LabelSize, ListItem, ListItemSpacing, ParentElement, Render,
    Styled, Toggleable, Tooltip, h_flex, rems_from_px, v_flex,
};
use workspace::{
    ModalView, Workspace,
    notifications::{
        DetachAndPromptErr, NotificationId, simple_message_notification::MessageNotification,
    },
};
use zed_actions::ForwardPort;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let is_dev_container = matches!(
            workspace.project().read(cx).remote_connection_options(cx),
            Some(RemoteConnectionOptions::Docker(_))
        );
        if !is_dev_container {
            return;
        }
        announce_detected_ports(workspace, cx);
        announce_unforwarded_ports(workspace, cx);
        workspace.register_action(|workspace, _: &ForwardPort, window, cx| {
            let Some(connection) = workspace
                .project()
                .read(cx)
                .remote_client()
                .and_then(|client| client.read(cx).remote_connection())
            else {
                return;
            };
            workspace.toggle_modal(window, cx, |window, cx| {
                ForwardedPortsModal::new(connection, window, cx)
            });
        });
    })
    .detach();
}

fn local_url(forwarded: &ForwardedPort) -> String {
    format!(
        "{}://localhost:{}",
        forwarded.protocol.scheme(),
        forwarded.local_port
    )
}

/// Tells the user about the ports that are forwarded because a program of
/// the container started listening on them, or opens them in the browser
/// when the configuration of the container asks for that.
fn announce_detected_ports(workspace: &Workspace, cx: &mut Context<Workspace>) {
    let Some(mut detected_ports) = workspace
        .project()
        .read(cx)
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.detected_ports())
    else {
        return;
    };
    cx.spawn(async move |workspace, cx| {
        while let Some(detected) = detected_ports.next().await {
            let url = local_url(&detected.port);
            if detected.open_in_browser {
                cx.update(|cx| cx.open_url(&url));
                continue;
            }
            let port = detected.port.port;
            let local_port = detected.port.local_port;
            let message = match &detected.port.label {
                Some(label) => format!(
                    "{label} (container port {port}) is now available on localhost:{local_port}."
                ),
                None => {
                    format!("Container port {port} is now available on localhost:{local_port}.")
                }
            };
            struct PortDetected;
            workspace.update(cx, |workspace, cx| {
                workspace.show_notification(
                    NotificationId::composite::<PortDetected>(usize::from(port)),
                    cx,
                    |cx| {
                        cx.new(|cx| {
                            MessageNotification::new(message, cx)
                                .primary_message("Open in Browser")
                                .primary_on_click(move |_, cx| cx.open_url(&url))
                        })
                    },
                );
            })?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// Tells the user about the ports that the configuration of the container
/// asks to forward and that could not be, which would otherwise look like
/// the service behind them not answering.
fn announce_unforwarded_ports(workspace: &Workspace, cx: &mut Context<Workspace>) {
    let Some(mut unforwarded_ports) = workspace
        .project()
        .read(cx)
        .remote_client()
        .and_then(|client| client.read(cx).remote_connection())
        .and_then(|connection| connection.unforwarded_ports())
    else {
        return;
    };
    cx.spawn(async move |workspace, cx| {
        while let Some(unforwarded) = unforwarded_ports.next().await {
            let port = unforwarded.port;
            let reason = unforwarded.reason;
            let message = match &unforwarded.label {
                Some(label) => {
                    format!("{label} (container port {port}) could not be forwarded: {reason}.")
                }
                None => format!("Container port {port} could not be forwarded: {reason}."),
            };
            struct PortNotForwarded;
            workspace.update(cx, |workspace, cx| {
                workspace.show_notification(
                    NotificationId::composite::<PortNotForwarded>(usize::from(port)),
                    cx,
                    |cx| cx.new(|cx| MessageNotification::new(message, cx)),
                );
            })?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

struct ForwardedPortsModal {
    picker: Entity<Picker<ForwardedPortsDelegate>>,
}

impl ForwardedPortsModal {
    fn new(
        connection: Arc<dyn RemoteConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = ForwardedPortsDelegate {
            modal: cx.weak_entity(),
            entries: port_entries("", &connection.forwarded_ports()),
            connection,
            selected_index: 0,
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

impl Render for ForwardedPortsModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(ui::rems(34_f32)).child(self.picker.clone())
    }
}

impl Focusable for ForwardedPortsModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ForwardedPortsModal {}
impl ModalView for ForwardedPortsModal {}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PortEntry {
    Forward(u16),
    Forwarded(ForwardedPort),
}

/// A query that is a port which is not forwarded yet offers to forward it,
/// ahead of the forwarded ports the query matches.
fn port_entries(query: &str, forwarded_ports: &[ForwardedPort]) -> Vec<PortEntry> {
    let query = query.trim();
    let new_port = query.parse::<u16>().ok().filter(|port| {
        *port != 0
            && !forwarded_ports
                .iter()
                .any(|forwarded| forwarded.port == *port)
    });
    new_port
        .map(PortEntry::Forward)
        .into_iter()
        .chain(
            forwarded_ports
                .iter()
                .filter(|forwarded| {
                    forwarded.port.to_string().contains(query)
                        || forwarded.local_port.to_string().contains(query)
                        || forwarded.label.as_ref().is_some_and(|label| {
                            label.to_lowercase().contains(&query.to_lowercase())
                        })
                })
                .cloned()
                .map(PortEntry::Forwarded),
        )
        .collect()
}

struct ForwardedPortsDelegate {
    modal: WeakEntity<ForwardedPortsModal>,
    connection: Arc<dyn RemoteConnection>,
    entries: Vec<PortEntry>,
    selected_index: usize,
    /// The focus handle of the picker, which the footer cannot read from the
    /// picker while it renders.
    focus_handle: Option<FocusHandle>,
}

impl ForwardedPortsDelegate {
    fn forward(&self, port: u16, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let forward = self.connection.forward_port(port);
        cx.spawn_in(window, async move |picker, cx| {
            forward.await?;
            picker.update_in(cx, |picker, window, cx| {
                picker.set_query("", window, cx);
                picker.refresh(window, cx);
            })
        })
        .detach_and_prompt_err(
            &format!("Failed to forward port {port}"),
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    }

    fn stop_forwarding(&self, port: u16, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.connection.stop_forwarding_port(port);
        cx.defer_in(window, |picker, window, cx| picker.refresh(window, cx));
    }
}

impl PickerDelegate for ForwardedPortsDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "forwarded ports"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Enter a port to forward or search forwarded ports…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(
            if self.connection.forwarded_ports().is_empty() {
                "No forwarded ports. Enter a port between 1 and 65535 to forward it."
            } else {
                "No matching ports. Enter a port between 1 and 65535 to forward it."
            }
            .into(),
        )
    }

    fn match_count(&self) -> usize {
        self.entries.len()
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
        self.entries = port_entries(&query, &self.connection.forwarded_ports());
        self.selected_index = self
            .selected_index
            .min(self.entries.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        match self.entries.get(self.selected_index).cloned() {
            Some(PortEntry::Forward(port)) => self.forward(port, window, cx),
            Some(PortEntry::Forwarded(forwarded)) => {
                if secondary {
                    if forwarded.relayed {
                        self.stop_forwarding(forwarded.port, window, cx);
                    }
                } else {
                    cx.open_url(&local_url(&forwarded));
                    self.dismissed(window, cx);
                }
            }
            None => {}
        }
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
        let item = ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected);
        Some(match self.entries.get(ix).cloned()? {
            PortEntry::Forward(port) => item
                .start_slot(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(format!("Forward Port {port}"))),
            PortEntry::Forwarded(forwarded) => item
                .start_slot(
                    Icon::new(IconName::Public)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .map(|this| {
                            let address = format!("localhost:{}", forwarded.local_port);
                            match forwarded.label.clone() {
                                // Only the label, which the configuration
                                // chooses, can be too long for the row.
                                Some(label) => this.child(Label::new(label).truncate()).child(
                                    div()
                                        .flex_shrink_0()
                                        .child(Label::new(address).color(Color::Muted)),
                                ),
                                None => this.child(Label::new(address)),
                            }
                        })
                        // Another program listens on the port of the
                        // container here.
                        .when(forwarded.local_port != forwarded.port, |this| {
                            this.child(
                                div().flex_shrink_0().child(
                                    Label::new(format!("Port {} in the container", forwarded.port))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        })
                        .when(!forwarded.relayed, |this| {
                            this.child(
                                div().flex_shrink_0().child(
                                    Label::new("Published by the container engine")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        }),
                )
                .when(forwarded.relayed, |this| {
                    this.end_slot(
                        IconButton::new(("stop-forwarding", ix), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Stop Forwarding"))
                            .on_click(cx.listener(move |picker, _, window, cx| {
                                cx.stop_propagation();
                                picker.delegate.stop_forwarding(forwarded.port, window, cx);
                            })),
                    )
                    .show_end_slot_on_hover()
                }),
        })
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let entry = self.entries.get(self.selected_index)?;
        let focus_handle = self.focus_handle.clone()?;
        let confirm_label = match entry {
            PortEntry::Forward(_) => "Forward",
            PortEntry::Forwarded(_) => "Open in Browser",
        };
        let can_stop = matches!(entry, PortEntry::Forwarded(forwarded) if forwarded.relayed);
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when(can_stop, |this| {
                    this.child(
                        Button::new("stop-forwarding-port", "Stop Forwarding")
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
                    Button::new("confirm-port", confirm_label)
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
}
