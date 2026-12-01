use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable,
    alert::Alert,
    button::{Button, ButtonVariants},
    table::{Table, TableBody, TableCell, TableHead, TableHeader, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::resources::{
    DeploymentSummary, EventSummary, NamespaceSummary, ServicePortSummary, ServiceSummary,
};

use super::{
    Browser, PodPanel, loading, namespace_override, pod_watch_view::PodWatchView,
    service_panel::same_service,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceKind {
    Overview,
    Pods,
    Deployments,
    Services,
    Applications,
    Namespaces,
    Nodes,
    Secrets,
    Events,
    Generic,
    Metrics,
    Helm,
}

impl ResourceKind {
    pub(super) const ALL: [Self; 12] = [
        Self::Overview,
        Self::Pods,
        Self::Deployments,
        Self::Services,
        Self::Applications,
        Self::Namespaces,
        Self::Nodes,
        Self::Secrets,
        Self::Events,
        Self::Generic,
        Self::Metrics,
        Self::Helm,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Pods => "Pods",
            Self::Deployments => "Deployments",
            Self::Services => "Services",
            Self::Applications => "Applications",
            Self::Namespaces => "Namespaces",
            Self::Nodes => "Nodes",
            Self::Secrets => "Secrets",
            Self::Events => "Events",
            Self::Generic => "API resources",
            Self::Metrics => "Metrics",
            Self::Helm => "Helm releases",
        }
    }

    pub(super) fn loading_label(self) -> &'static str {
        match self {
            Self::Overview => "Loading cluster overview…",
            Self::Pods => "Loading pods…",
            Self::Deployments => "Loading deployments…",
            Self::Services => "Loading services…",
            Self::Applications => "Loading applications…",
            Self::Namespaces => "Loading namespaces…",
            Self::Nodes => "Loading nodes…",
            Self::Secrets => "Loading Secret metadata…",
            Self::Events => "Loading events…",
            Self::Generic => "Preparing API discovery…",
            Self::Metrics => "Loading metrics…",
            Self::Helm => "Loading Helm releases…",
        }
    }

    pub(super) fn error_title(self) -> &'static str {
        match self {
            Self::Overview => "Could not load the cluster overview",
            Self::Pods => "Could not load pods",
            Self::Deployments => "Could not load deployments",
            Self::Services => "Could not load services",
            Self::Applications => "Could not load applications",
            Self::Namespaces => "Could not load namespaces",
            Self::Nodes => "Could not load nodes",
            Self::Secrets => "Could not load Secret metadata",
            Self::Events => "Could not load events",
            Self::Generic => "Could not discover API resources",
            Self::Metrics => "Could not load metrics",
            Self::Helm => "Could not load Helm releases",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum EventScope {
    #[default]
    ActiveNamespace,
    AllNamespaces,
}

impl EventScope {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ActiveNamespace => "Active namespace",
            Self::AllNamespaces => "All namespaces",
        }
    }
}

pub(super) enum Resources {
    Pods(PodWatchView),
    Deployments(Vec<DeploymentSummary>),
    Services(Vec<ServiceSummary>),
    Namespaces(Vec<NamespaceSummary>),
    Events(EventScope, Vec<EventSummary>),
}

impl Resources {
    pub(super) fn render(
        &self,
        query: &str,
        namespace: &str,
        pod: Option<&Entity<PodPanel>>,
        deployment: Option<&str>,
        service: Option<&ServiceSummary>,
        cx: &Context<Browser>,
    ) -> AnyElement {
        match self {
            Self::Pods(watch) => {
                let Some(items) = watch.snapshot() else {
                    return if watch.stopped() {
                        Alert::error("pod-watch-error", watch.message().unwrap_or_default())
                            .title("Pod watch stopped")
                            .into_any_element()
                    } else {
                        loading("Waiting for a pod snapshot…")
                    };
                };
                let theme = cx.theme();
                let selected = pod.map(|pod| &pod.read(cx).target);
                let status = px(132.);
                let restarts = px(76.);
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
                            let selected =
                                selected.is_some_and(|target| target.matches_summary(pod));
                            let phase_color = match pod.status.as_str() {
                                "Running" | "Succeeded" | "Completed" => theme.success,
                                "Unknown" => theme.muted_foreground,
                                _ => theme.warning,
                            };
                            TableRow::new()
                                .when(selected, |row| row.bg(theme.primary.opacity(0.13)))
                                .child(name_cell(
                                    Button::new(SharedString::from(format!("pod-{name}")))
                                        .ghost()
                                        .child(
                                            div().w_full().min_w_0().truncate().child(name.clone()),
                                        )
                                        .accessibility_label(format!(
                                            "Open pod {name}, {}, {} restarts",
                                            pod.status, pod.restarts
                                        ))
                                        .w_full()
                                        .min_w_0()
                                        .selected(selected)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_pod(&name, window, cx);
                                        })),
                                ))
                                .child(
                                    TableCell::new().w(status).flex_shrink_0().child(
                                        div()
                                            .flex()
                                            .min_w_0()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .size_2()
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(phase_color),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .child(pod.status.clone()),
                                            ),
                                    ),
                                )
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
                            let name = item.name.clone();
                            TableRow::new()
                                .child(name_cell(
                                    Button::new(SharedString::from(format!("deployment-{name}")))
                                        .label(name.clone())
                                        .accessibility_label(format!(
                                            "Open deployment {name}, {} of {} replicas ready",
                                            item.ready_replicas, item.desired_replicas,
                                        ))
                                        .w_full()
                                        .min_w_0()
                                        .justify_start()
                                        .selected(deployment == Some(name.as_str()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_deployment(&name, window, cx);
                                        })),
                                ))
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
                            let selection = item.clone();
                            let has_uid = item.uid.as_deref().is_some_and(|uid| !uid.is_empty());
                            TableRow::new()
                                .child(name_cell(
                                    Button::new(SharedString::from(format!(
                                        "service-{}",
                                        item.name
                                    )))
                                    .label(item.name.clone())
                                    .accessibility_label(if has_uid {
                                        format!("Open Service {}, {}", item.name, item.service_type)
                                    } else {
                                        format!(
                                            "Service {} details unavailable without a UID",
                                            item.name
                                        )
                                    })
                                    .w_full()
                                    .min_w_0()
                                    .justify_start()
                                    .disabled(!has_uid)
                                    .selected(
                                        service.is_some_and(|current| same_service(current, item)),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_service(&selection, window, cx);
                                    })),
                                ))
                                .child(cell(service_type, item.service_type.clone()))
                                .child(cell(address, service_address(item).to_owned()))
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
            Self::Events(scope, items) => {
                let event_namespace = px(155.);
                let reason = px(170.);
                let object = px(180.);
                let message = px(310.);
                let time = px(195.);
                table(
                    match scope {
                        EventScope::ActiveNamespace => "Events in the active namespace",
                        EventScope::AllNamespaces => "Events across all namespaces",
                    },
                    match scope {
                        EventScope::ActiveNamespace => "No events in this namespace.",
                        EventScope::AllNamespaces => "No events across namespaces.",
                    },
                    items.is_empty(),
                    &[
                        ("Namespace", event_namespace),
                        ("Reason", reason),
                        ("Object", object),
                        ("Message", message),
                        ("Time", time),
                    ],
                    items
                        .iter()
                        .filter(|item| event_matches(item, query))
                        .map(|item| {
                            TableRow::new()
                                .child(name_cell(item.name.clone()))
                                .child(cell(event_namespace, item.namespace.clone()))
                                .child(cell(reason, event_reason(item)))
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

pub(super) fn event_matches(event: &EventSummary, query: &str) -> bool {
    event.name.contains(query)
        || event.object_name.contains(query)
        || event.namespace.contains(query)
}

pub(super) fn event_reason(event: &EventSummary) -> String {
    if event.event_type.is_empty() {
        event.reason.clone()
    } else {
        format!("{} · {}", event.event_type, event.reason)
    }
}

pub(super) fn service_address(service: &ServiceSummary) -> &str {
    match service
        .external_name
        .as_deref()
        .or(service.cluster_ip.as_deref())
    {
        Some("None") => "Headless",
        Some(address) => address,
        None => "—",
    }
}

pub(super) fn service_ports(ports: &[ServicePortSummary]) -> String {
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

pub(super) fn name_cell(value: impl IntoElement) -> TableCell {
    TableCell::new().flex_1().min_w_0().child(value)
}

pub(super) fn cell(width: Pixels, value: String) -> TableCell {
    TableCell::new()
        .w(width)
        .flex_shrink_0()
        .child(div().min_w_0().child(value))
}

pub(super) fn table(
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
