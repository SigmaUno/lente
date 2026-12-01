use std::net::SocketAddr;

use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::port_forward::{PortForwardHandle, PortForwardRequest, PortForwardState};

use super::{Details, PodPanel, run_on_tokio};
use crate::browser::resources::status_pill;

pub(super) const PORT_FORWARD_TAB: usize = 8;

const MAX_ACTIVE_FORWARDS: usize = 8;

struct ActiveForward {
    id: u64,
    local_addr: SocketAddr,
    remote_port: u16,
    active_connections: usize,
    total_connections: usize,
    last_error: Option<String>,
    handle: Option<PortForwardHandle>,
    _watcher: Task<()>,
}

impl ActiveForward {
    fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.stop();
        }
    }
}

impl Drop for ActiveForward {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct PortForwardView {
    local_port_input: Entity<InputState>,
    remote_port_input: Entity<InputState>,
    forwards: Vec<ActiveForward>,
    starting: Option<Task<()>>,
    error: Option<String>,
    next_id: u64,
    revision: u64,
    _subscriptions: [Subscription; 2],
}

impl PortForwardView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<PodPanel>) -> Self {
        let local_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("Auto (0)"));
        let remote_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("8080"));
        let sub_local = cx.subscribe_in(&local_port_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.start_pod_port_forward(cx);
            }
        });
        let sub_remote = cx.subscribe_in(&remote_port_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.start_pod_port_forward(cx);
            }
        });
        Self {
            local_port_input,
            remote_port_input,
            forwards: Vec::new(),
            starting: None,
            error: None,
            next_id: 1,
            revision: 0,
            _subscriptions: [sub_local, sub_remote],
        }
    }

    pub(super) fn cancel(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.starting = None;
        for forward in &mut self.forwards {
            forward.stop();
        }
        self.forwards.clear();
    }
}

fn parse_ports(local_raw: &str, remote_raw: &str) -> Result<(u16, u16), &'static str> {
    let remote = remote_raw
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or("Enter a Pod target port between 1 and 65535.")?;
    let local_trimmed = local_raw.trim();
    let local = if local_trimmed.is_empty() {
        0
    } else {
        local_trimmed
            .parse::<u16>()
            .map_err(|_| "Enter a local port between 0 (auto) and 65535.")?
    };
    Ok((local, remote))
}

impl PodPanel {
    fn start_pod_port_forward(&mut self, cx: &mut Context<Self>) {
        if self.port_forward.starting.is_some() {
            return;
        }
        if self.port_forward.forwards.len() >= MAX_ACTIVE_FORWARDS {
            self.port_forward.error = Some(format!(
                "At most {MAX_ACTIVE_FORWARDS} active forwards are allowed per Pod."
            ));
            cx.notify();
            return;
        }
        let Some(uid) = self.verified_action_uid().map(str::to_owned) else {
            self.port_forward.error = Some(
                "Pod identity could not be verified. Select the Pod again from the list.".into(),
            );
            cx.notify();
            return;
        };
        let local_raw = self.port_forward.local_port_input.read(cx).value();
        let remote_raw = self.port_forward.remote_port_input.read(cx).value();
        let (local_port, remote_port) = match parse_ports(local_raw.as_str(), remote_raw.as_str()) {
            Ok(ports) => ports,
            Err(msg) => {
                self.port_forward.error = Some(msg.into());
                cx.notify();
                return;
            }
        };

        self.port_forward.error = None;
        let revision = self.port_forward.revision;
        let request = PortForwardRequest {
            namespace: self.access.namespace_name().to_owned(),
            pod_name: self.target.name.clone(),
            pod_uid: uid,
            local_port,
            remote_port,
        };
        let access = self.access.clone();
        let started = run_on_tokio(&self.runtime, access.start_port_forward(request));
        self.port_forward.starting = Some(cx.spawn(async move |this, cx| {
            let result = match started.await {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.port_forward.revision == revision {
                            this.port_forward.starting = None;
                            this.port_forward.error = Some(error.to_string());
                            cx.notify();
                        }
                    });
                    return;
                }
                Err(_) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.port_forward.revision == revision {
                            this.port_forward.starting = None;
                            this.port_forward.error =
                                Some("Could not start local port forwarding.".into());
                            cx.notify();
                        }
                    });
                    return;
                }
            };

            let (handle, mut state_rx) = result;
            let local_addr = handle.local_addr();
            let remote_port = handle.remote_port();
            let _ = this.update(cx, |this, cx| {
                if this.port_forward.revision != revision {
                    handle.stop();
                    return;
                }
                this.port_forward.starting = None;
                let id = this.port_forward.next_id;
                this.port_forward.next_id = this.port_forward.next_id.wrapping_add(1);
                let watcher = cx.spawn(async move |panel, cx| {
                    while state_rx.changed().await.is_ok() {
                        let snapshot: PortForwardState = state_rx.borrow().clone();
                        let keep = panel
                            .update(cx, |panel, cx| {
                                if panel.port_forward.revision != revision {
                                    return false;
                                }
                                if let Some(entry) =
                                    panel.port_forward.forwards.iter_mut().find(|f| f.id == id)
                                {
                                    entry.active_connections = snapshot.active_connections;
                                    entry.total_connections = snapshot.total_connections;
                                    entry.last_error =
                                        snapshot.last_error.as_ref().map(ToString::to_string);
                                    cx.notify();
                                    !snapshot.stopped
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if !keep {
                            break;
                        }
                    }
                });
                this.port_forward.forwards.push(ActiveForward {
                    id,
                    local_addr,
                    remote_port,
                    active_connections: 0,
                    total_connections: 0,
                    last_error: None,
                    handle: Some(handle),
                    _watcher: watcher,
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn stop_pod_port_forward(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self.port_forward.forwards.iter().position(|f| f.id == id) {
            let mut removed = self.port_forward.forwards.remove(pos);
            removed.stop();
            cx.notify();
        }
    }

    pub(super) fn port_forward_view(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let verified =
            matches!(&self.details, Details::Ready { .. }) && self.verified_action_uid().is_some();
        let starting = self.port_forward.starting.is_some();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.sidebar)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Localhost-only (127.0.0.1) forwarding for {} · {}/{}",
                                self.access.context_name(),
                                self.access.namespace_name(),
                                self.target.name
                            )),
                    )
                    .child(status_pill(
                        format!("{} active", self.port_forward.forwards.len()),
                        if self.port_forward.forwards.is_empty() {
                            theme.muted_foreground
                        } else {
                            theme.success
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap_2()
                    .child(
                        div()
                            .w(px(130.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .mb_1()
                                    .child("Pod port"),
                            )
                            .child(
                                Input::new(&self.port_forward.remote_port_input)
                                    .aria_label("Remote Pod port")
                                    .disabled(!verified || starting),
                            ),
                    )
                    .child(
                        div()
                            .w(px(130.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .mb_1()
                                    .child("Local port"),
                            )
                            .child(
                                Input::new(&self.port_forward.local_port_input)
                                    .aria_label("Local 127.0.0.1 port")
                                    .disabled(!verified || starting),
                            ),
                    )
                    .child(
                        Button::new("start-port-forward")
                            .label(if starting {
                                "Starting…"
                            } else {
                                "Start forward"
                            })
                            .disabled(!verified || starting)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_pod_port_forward(cx);
                            })),
                    ),
            )
            .when_some(self.port_forward.error.as_ref(), |view, error| {
                view.child(
                    Alert::error("port-forward-error", error.clone())
                        .title("Could not start port forwarding"),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(self.port_forward.forwards.is_empty(), |list| {
                        list.child(crate::ui::empty_state(
                            IconName::Network,
                            "No active localhost port forwards",
                            "Enter a Pod port above to open a 127.0.0.1 tunnel. All forwards stop automatically when you close this Pod or switch contexts.",
                            cx,
                        ))
                    })
                    .children(self.port_forward.forwards.iter().map(|forward| {
                        let id = forward.id;
                        let addr = forward.local_addr.to_string();
                        let copy_addr = addr.clone();
                        let status_color = if forward.last_error.is_some() {
                            theme.warning
                        } else if forward.active_connections > 0 {
                            theme.primary
                        } else {
                            theme.success
                        };
                        let status_label = if forward.active_connections > 0 {
                            format!("{} active", forward.active_connections)
                        } else {
                            "Listening".into()
                        };
                        crate::ui::surface_card(cx)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .font_family("monospace")
                                                    .font_semibold()
                                                    .child(format!(
                                                        "{addr} → :{}",
                                                        forward.remote_port
                                                    )),
                                            )
                                            .child(status_pill(status_label, status_color))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(format!(
                                                        "{} total",
                                                        forward.total_connections
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new(("copy-forward", id as usize))
                                                    .ghost()
                                                    .icon(IconName::Copy)
                                                    .label("Copy")
                                                    .on_click(move |_, window, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                copy_addr.clone(),
                                                            ),
                                                        );
                                                        crate::ui::toast_success(
                                                            "Address copied",
                                                            format!("Copied {copy_addr} to clipboard."),
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                            )
                                            .child(
                                                Button::new(("stop-forward", id as usize))
                                                    .label("Stop")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.stop_pod_port_forward(id, cx);
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            .when_some(forward.last_error.as_ref(), |card, err| {
                                card.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.danger)
                                        .child(err.clone()),
                                )
                            })
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::parse_ports;

    #[test]
    fn validates_local_and_remote_port_inputs() {
        assert_eq!(parse_ports("", "8080"), Ok((0, 8080)));
        assert_eq!(parse_ports("18080", "80"), Ok((18080, 80)));
        assert_eq!(parse_ports("0", "443"), Ok((0, 443)));
        assert!(parse_ports("", "0").is_err());
        assert!(parse_ports("", "abc").is_err());
        assert!(parse_ports("70000", "80").is_err());
    }
}
