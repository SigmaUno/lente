use gpui_kit::component::{
    Disableable, Selectable,
    alert::Alert,
    button::Button,
    table::{Table, TableBody, TableCell, TableHead, TableHeader, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    pods::PodSummary,
    resources::{
        DeploymentSummary, EventSummary, NamespaceSummary, ServicePortSummary, ServiceSummary,
    },
};

use super::{Browser, PodPanel, namespace_override};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceKind {
    Pods,
    Deployments,
    Services,
    Namespaces,
    Events,
}

impl ResourceKind {
    pub(super) const ALL: [Self; 5] = [
        Self::Pods,
        Self::Deployments,
        Self::Services,
        Self::Namespaces,
        Self::Events,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Pods => "Pods",
            Self::Deployments => "Deployments",
            Self::Services => "Services",
            Self::Namespaces => "Namespaces",
            Self::Events => "Events",
        }
    }

    pub(super) fn loading_label(self) -> &'static str {
        match self {
            Self::Pods => "Loading pods…",
            Self::Deployments => "Loading deployments…",
            Self::Services => "Loading services…",
            Self::Namespaces => "Loading namespaces…",
            Self::Events => "Loading events…",
        }
    }

    pub(super) fn error_title(self) -> &'static str {
        match self {
            Self::Pods => "Could not load pods",
            Self::Deployments => "Could not load deployments",
            Self::Services => "Could not load services",
            Self::Namespaces => "Could not load namespaces",
            Self::Events => "Could not load events",
        }
    }
}

pub(super) enum Resources {
    Pods(Vec<PodSummary>),
    Deployments(Vec<DeploymentSummary>),
    Services(Vec<ServiceSummary>),
    Namespaces(Vec<NamespaceSummary>),
    Events(Vec<EventSummary>),
}

impl Resources {
    pub(super) fn render(
        &self,
        query: &str,
        namespace: &str,
        pod: Option<&Entity<PodPanel>>,
        cx: &Context<Browser>,
    ) -> AnyElement {
        match self {
            Self::Pods(items) => {
                let selected = pod.map(|pod| pod.read(cx).name.as_str());
                let status = px(160.);
                let restarts = px(90.);
                table(
                    "Pods in the selected namespace",
                    "No pods in this namespace.",
                    items.is_empty(),
                    &[("Status", status), ("Restarts", restarts)],
                    items
                        .iter()
                        .filter(|pod| pod.name.contains(query))
                        .map(|pod| {
                            let name = pod.name.clone();
                            TableRow::new()
                                .child(name_cell(
                                    Button::new(SharedString::from(format!("pod-{name}")))
                                        .label(name.clone())
                                        .accessibility_label(format!(
                                            "Open pod {name}, {}, {} restarts",
                                            pod.status, pod.restarts
                                        ))
                                        .w_full()
                                        .min_w_0()
                                        .justify_start()
                                        .selected(selected == Some(name.as_str()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_pod(&name, window, cx);
                                        })),
                                ))
                                .child(cell(status, pod.status.clone()))
                                .child(cell(restarts, pod.restarts.to_string()))
                        }),
                )
            }
            Self::Deployments(items) => {
                let count = px(94.);
                table(
                    "Deployments in the selected namespace",
                    "No deployments in this namespace.",
                    items.is_empty(),
                    &[("Desired", count), ("Ready", count), ("Available", count)],
                    items
                        .iter()
                        .filter(|item| item.name.contains(query))
                        .map(|item| {
                            TableRow::new()
                                .child(name_cell(item.name.clone()))
                                .child(cell(count, item.desired_replicas.to_string()))
                                .child(cell(count, item.ready_replicas.to_string()))
                                .child(cell(count, item.available_replicas.to_string()))
                        }),
                )
            }
            Self::Services(items) => {
                let service_type = px(118.);
                let address = px(160.);
                let ports = px(190.);
                table(
                    "Services in the selected namespace",
                    "No services in this namespace.",
                    items.is_empty(),
                    &[
                        ("Type", service_type),
                        ("Address", address),
                        ("Ports", ports),
                    ],
                    items
                        .iter()
                        .filter(|item| item.name.contains(query))
                        .map(|item| {
                            let host = item
                                .external_name
                                .as_deref()
                                .or(item.cluster_ip.as_deref())
                                .unwrap_or("—");
                            let host = if host == "None" { "Headless" } else { host };
                            TableRow::new()
                                .child(name_cell(item.name.clone()))
                                .child(cell(service_type, item.service_type.clone()))
                                .child(cell(address, host.to_owned()))
                                .child(cell(ports, service_ports(&item.ports)))
                        }),
                )
            }
            Self::Namespaces(items) => {
                let phase = px(140.);
                table(
                    "Namespaces in the selected context",
                    "No namespaces in this context.",
                    items.is_empty(),
                    &[("Phase", phase)],
                    items
                        .iter()
                        .filter(|item| item.name.contains(query))
                        .map(|item| {
                            let name = item.name.clone();
                            let current = name == namespace;
                            let scope = if current { ", current namespace" } else { "" };
                            TableRow::new()
                                .child(name_cell(
                                    Button::new(SharedString::from(format!("namespace-{name}")))
                                        .label(name.clone())
                                        .accessibility_label(format!(
                                            "Use namespace {name}, {}{scope}",
                                            item.phase
                                        ))
                                        .w_full()
                                        .min_w_0()
                                        .justify_start()
                                        .selected(current)
                                        .disabled(
                                            namespace_override(&name) != Ok(Some(name.as_str())),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.use_namespace(&name, window, cx);
                                        })),
                                ))
                                .child(cell(phase, item.phase.clone()))
                        }),
                )
            }
            Self::Events(items) => {
                let reason = px(170.);
                let object = px(180.);
                let message = px(310.);
                let time = px(195.);
                table(
                    "Events in the selected namespace",
                    "No events in this namespace.",
                    items.is_empty(),
                    &[
                        ("Reason", reason),
                        ("Object", object),
                        ("Message", message),
                        ("Time", time),
                    ],
                    items
                        .iter()
                        .filter(|item| {
                            item.name.contains(query) || item.object_name.contains(query)
                        })
                        .map(|item| {
                            let reason_label = if item.event_type.is_empty() {
                                item.reason.clone()
                            } else {
                                format!("{} · {}", item.event_type, item.reason)
                            };
                            TableRow::new()
                                .child(name_cell(item.name.clone()))
                                .child(cell(reason, reason_label))
                                .child(cell(
                                    object,
                                    format!("{} {}", item.object_kind, item.object_name),
                                ))
                                .child(cell(message, item.message.clone()))
                                .child(cell(time, item.time.clone()))
                        }),
                )
            }
        }
    }
}

pub(super) fn search_query(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn service_ports(ports: &[ServicePortSummary]) -> String {
    if ports.is_empty() {
        return "—".into();
    }
    ports
        .iter()
        .map(|port| match port.node_port {
            Some(node) => format!("{}/{} (node {node})", port.port, port.protocol),
            None => format!("{}/{}", port.port, port.protocol),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn name_cell(value: impl IntoElement) -> TableCell {
    TableCell::new().flex_1().min_w_0().child(value)
}

fn cell(width: Pixels, value: String) -> TableCell {
    TableCell::new()
        .w(width)
        .flex_shrink_0()
        .child(div().min_w_0().child(value))
}

fn table(
    label: &'static str,
    empty: &'static str,
    is_empty: bool,
    columns: &[(&'static str, Pixels)],
    rows: impl Iterator<Item = TableRow>,
) -> AnyElement {
    let mut rows = rows.peekable();
    if rows.peek().is_none() {
        let message = if is_empty {
            empty
        } else {
            "No matching names."
        };
        return Alert::info("empty-resources", message).into_any_element();
    }

    let min_width = columns
        .iter()
        .fold(px(120.), |total, (_, width)| total + *width);
    Table::new()
        .min_w(min_width)
        .accessibility_label(label)
        .child(
            TableHeader::new().child(
                TableRow::new()
                    .child(TableHead::new().flex_1().min_w_0().child("Name"))
                    .children(columns.iter().map(|(name, width)| {
                        TableHead::new().w(*width).flex_shrink_0().child(*name)
                    })),
            ),
        )
        .child(TableBody::new().children(rows))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{ServicePortSummary, search_query, service_ports};

    #[test]
    fn fixture_names_and_service_ports_are_searchable_and_readable() {
        let query = search_query("  WEB\t");
        let names = ["api", "web", "web-canary"];
        assert_eq!(
            names
                .into_iter()
                .filter(|name| name.contains(&query))
                .collect::<Vec<_>>(),
            ["web", "web-canary"]
        );
        assert_eq!(
            service_ports(&[
                ServicePortSummary {
                    port: 443,
                    protocol: "TCP".into(),
                    node_port: Some(30443)
                },
                ServicePortSummary {
                    port: 53,
                    protocol: "UDP".into(),
                    node_port: None
                },
            ]),
            "443/TCP (node 30443), 53/UDP"
        );
        assert_eq!(service_ports(&[]), "—");
    }
}
