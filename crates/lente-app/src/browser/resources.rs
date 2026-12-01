use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Selectable, StyledExt,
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
    Browser, PodPanel,
    generic_browser::PinnedResource,
    loading, namespace_override,
    pod_watch_view::PodWatchView,
    service_panel::same_service,
    table_sort::{
        SortDirection, TableSort, sort_deployments, sort_events, sort_namespaces, sort_pods,
        sort_services,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ResourceKind {
    Overview,
    Pods,
    Deployments,
    DaemonSets,
    ReplicaSets,
    StatefulSets,
    ReplicationControllers,
    Jobs,
    CronJobs,
    ConfigMaps,
    Secrets,
    ResourceQuotas,
    LimitRanges,
    HorizontalPodAutoscalers,
    PodDisruptionBudgets,
    Services,
    EndpointSlices,
    Endpoints,
    Ingresses,
    IngressClasses,
    NetworkPolicies,
    GatewayClasses,
    Gateways,
    HttpRoutes,
    BackendTlsPolicies,
    GrpcRoutes,
    ReferenceGrants,
    TlsRoutes,
    PersistentVolumeClaims,
    PersistentVolumes,
    StorageClasses,
    ResourceSlices,
    DeviceClasses,
    ResourceClaims,
    ServiceAccounts,
    ClusterRoles,
    Roles,
    ClusterRoleBindings,
    RoleBindings,
    CustomResourceDefinitions,
    Applications,
    Namespaces,
    Nodes,
    Events,
    Generic,
    Metrics,
    Helm,
}

impl ResourceKind {
    pub(super) const ALL: [Self; 47] = [
        Self::Overview,
        Self::Pods,
        Self::Deployments,
        Self::DaemonSets,
        Self::ReplicaSets,
        Self::StatefulSets,
        Self::ReplicationControllers,
        Self::Jobs,
        Self::CronJobs,
        Self::ConfigMaps,
        Self::Secrets,
        Self::ResourceQuotas,
        Self::LimitRanges,
        Self::HorizontalPodAutoscalers,
        Self::PodDisruptionBudgets,
        Self::Services,
        Self::EndpointSlices,
        Self::Endpoints,
        Self::Ingresses,
        Self::IngressClasses,
        Self::NetworkPolicies,
        Self::GatewayClasses,
        Self::Gateways,
        Self::HttpRoutes,
        Self::BackendTlsPolicies,
        Self::GrpcRoutes,
        Self::ReferenceGrants,
        Self::TlsRoutes,
        Self::PersistentVolumeClaims,
        Self::PersistentVolumes,
        Self::StorageClasses,
        Self::ResourceSlices,
        Self::DeviceClasses,
        Self::ResourceClaims,
        Self::ServiceAccounts,
        Self::ClusterRoles,
        Self::Roles,
        Self::ClusterRoleBindings,
        Self::RoleBindings,
        Self::CustomResourceDefinitions,
        Self::Applications,
        Self::Namespaces,
        Self::Nodes,
        Self::Events,
        Self::Generic,
        Self::Metrics,
        Self::Helm,
    ];

    pub(super) fn pinned_resource(self) -> Option<PinnedResource> {
        Some(match self {
            Self::DaemonSets => PinnedResource {
                group: "apps",
                kind: "DaemonSet",
                plural: "daemonsets",
                label: "DaemonSets",
            },
            Self::ReplicaSets => PinnedResource {
                group: "apps",
                kind: "ReplicaSet",
                plural: "replicasets",
                label: "ReplicaSets",
            },
            Self::StatefulSets => PinnedResource {
                group: "apps",
                kind: "StatefulSet",
                plural: "statefulsets",
                label: "StatefulSets",
            },
            Self::ReplicationControllers => PinnedResource {
                group: "",
                kind: "ReplicationController",
                plural: "replicationcontrollers",
                label: "Replication Controllers",
            },
            Self::Jobs => PinnedResource {
                group: "batch",
                kind: "Job",
                plural: "jobs",
                label: "Jobs",
            },
            Self::CronJobs => PinnedResource {
                group: "batch",
                kind: "CronJob",
                plural: "cronjobs",
                label: "CronJobs",
            },
            Self::ConfigMaps => PinnedResource {
                group: "",
                kind: "ConfigMap",
                plural: "configmaps",
                label: "ConfigMaps",
            },
            Self::ResourceQuotas => PinnedResource {
                group: "",
                kind: "ResourceQuota",
                plural: "resourcequotas",
                label: "Resource Quotas",
            },
            Self::LimitRanges => PinnedResource {
                group: "",
                kind: "LimitRange",
                plural: "limitranges",
                label: "Limit Ranges",
            },
            Self::HorizontalPodAutoscalers => PinnedResource {
                group: "autoscaling",
                kind: "HorizontalPodAutoscaler",
                plural: "horizontalpodautoscalers",
                label: "Horizontal Pod Autoscalers",
            },
            Self::PodDisruptionBudgets => PinnedResource {
                group: "policy",
                kind: "PodDisruptionBudget",
                plural: "poddisruptionbudgets",
                label: "Pod Disruption Budgets",
            },
            Self::EndpointSlices => PinnedResource {
                group: "discovery.k8s.io",
                kind: "EndpointSlice",
                plural: "endpointslices",
                label: "Endpoint Slices",
            },
            Self::Endpoints => PinnedResource {
                group: "",
                kind: "Endpoints",
                plural: "endpoints",
                label: "Endpoints",
            },
            Self::Ingresses => PinnedResource {
                group: "networking.k8s.io",
                kind: "Ingress",
                plural: "ingresses",
                label: "Ingresses",
            },
            Self::IngressClasses => PinnedResource {
                group: "networking.k8s.io",
                kind: "IngressClass",
                plural: "ingressclasses",
                label: "Ingress Classes",
            },
            Self::NetworkPolicies => PinnedResource {
                group: "networking.k8s.io",
                kind: "NetworkPolicy",
                plural: "networkpolicies",
                label: "Network Policies",
            },
            Self::GatewayClasses => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "GatewayClass",
                plural: "gatewayclasses",
                label: "Gateway Classes",
            },
            Self::Gateways => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "Gateway",
                plural: "gateways",
                label: "Gateways",
            },
            Self::HttpRoutes => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "HTTPRoute",
                plural: "httproutes",
                label: "HTTP Routes",
            },
            Self::BackendTlsPolicies => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "BackendTLSPolicy",
                plural: "backendtlspolicies",
                label: "Backend TLS Policies",
            },
            Self::GrpcRoutes => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "GRPCRoute",
                plural: "grpcroutes",
                label: "gRPC Routes",
            },
            Self::ReferenceGrants => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "ReferenceGrant",
                plural: "referencegrants",
                label: "Reference Grants",
            },
            Self::TlsRoutes => PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "TLSRoute",
                plural: "tlsroutes",
                label: "TLS Routes",
            },
            Self::PersistentVolumeClaims => PinnedResource {
                group: "",
                kind: "PersistentVolumeClaim",
                plural: "persistentvolumeclaims",
                label: "Persistent Volume Claims",
            },
            Self::PersistentVolumes => PinnedResource {
                group: "",
                kind: "PersistentVolume",
                plural: "persistentvolumes",
                label: "Persistent Volumes",
            },
            Self::StorageClasses => PinnedResource {
                group: "storage.k8s.io",
                kind: "StorageClass",
                plural: "storageclasses",
                label: "Storage Classes",
            },
            Self::ResourceSlices => PinnedResource {
                group: "resource.k8s.io",
                kind: "ResourceSlice",
                plural: "resourceslices",
                label: "Resource Slices",
            },
            Self::DeviceClasses => PinnedResource {
                group: "resource.k8s.io",
                kind: "DeviceClass",
                plural: "deviceclasses",
                label: "Device Classes",
            },
            Self::ResourceClaims => PinnedResource {
                group: "resource.k8s.io",
                kind: "ResourceClaim",
                plural: "resourceclaims",
                label: "Resource Claims",
            },
            Self::ServiceAccounts => PinnedResource {
                group: "",
                kind: "ServiceAccount",
                plural: "serviceaccounts",
                label: "Service Accounts",
            },
            Self::ClusterRoles => PinnedResource {
                group: "rbac.authorization.k8s.io",
                kind: "ClusterRole",
                plural: "clusterroles",
                label: "Cluster Roles",
            },
            Self::Roles => PinnedResource {
                group: "rbac.authorization.k8s.io",
                kind: "Role",
                plural: "roles",
                label: "Roles",
            },
            Self::ClusterRoleBindings => PinnedResource {
                group: "rbac.authorization.k8s.io",
                kind: "ClusterRoleBinding",
                plural: "clusterrolebindings",
                label: "Cluster Role Bindings",
            },
            Self::RoleBindings => PinnedResource {
                group: "rbac.authorization.k8s.io",
                kind: "RoleBinding",
                plural: "rolebindings",
                label: "Role Bindings",
            },
            Self::CustomResourceDefinitions => PinnedResource {
                group: "apiextensions.k8s.io",
                kind: "CustomResourceDefinition",
                plural: "customresourcedefinitions",
                label: "Definitions",
            },
            _ => return None,
        })
    }

    pub(super) fn uses_generic_browser(self) -> bool {
        self == Self::Generic || self.pinned_resource().is_some()
    }

    pub(super) fn label(self) -> &'static str {
        if let Some(pinned) = self.pinned_resource() {
            return pinned.label;
        }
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
            _ => unreachable!("pinned resources return early"),
        }
    }

    pub(super) fn loading_label(self) -> &'static str {
        if self.uses_generic_browser() {
            return "Preparing API discovery…";
        }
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
            Self::Metrics => "Loading metrics…",
            Self::Helm => "Loading Helm releases…",
            _ => "Loading resources…",
        }
    }

    pub(super) fn error_title(self) -> &'static str {
        if self.uses_generic_browser() {
            return "Could not discover API resources";
        }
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
            Self::Metrics => "Could not load metrics",
            Self::Helm => "Could not load Helm releases",
            _ => "Could not load resources",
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
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render(
        &self,
        query: &str,
        namespace: &str,
        sort: TableSort,
        pod: Option<&Entity<PodPanel>>,
        deployment: Option<&str>,
        service: Option<&ServiceSummary>,
        cx: &Context<Browser>,
    ) -> AnyElement {
        let theme = cx.theme();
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
                let selected = pod.map(|pod| &pod.read(cx).target);
                let ns_col = px(148.);
                let status = px(148.);
                let restarts = px(88.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|pod| pod.name.contains(query) || pod.namespace.contains(query))
                    .collect();
                sort_pods(&mut visible, sort);
                sortable_table(
                    ResourceKind::Pods,
                    sort,
                    "Pods in the selected scope",
                    "No pods in this scope.",
                    items.is_empty(),
                    &[
                        SortableColumn::asc("Namespace", ns_col),
                        SortableColumn::asc("Status", status),
                        SortableColumn::desc("Restarts", restarts),
                    ],
                    visible.into_iter().map(|pod| {
                        let name = pod.name.clone();
                        let pod_ns = pod.namespace.clone();
                        let click_ns = pod_ns.clone();
                        let is_selected =
                            selected.is_some_and(|target| target.matches_summary(pod));
                        let phase_color = pod_phase_color(&pod.status, theme);
                        TableRow::new()
                            .when(is_selected, |row| row.bg(theme.primary.opacity(0.13)))
                            .child(name_cell(
                                row_button(
                                    SharedString::from(format!("pod-{pod_ns}-{name}")),
                                    name.clone(),
                                    format!(
                                        "Open pod {name}, {}, {} restarts",
                                        pod.status, pod.restarts
                                    ),
                                    is_selected,
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.open_pod(&name, Some(&click_ns), window, cx);
                                    },
                                )),
                            ))
                            .child(namespace_cell(
                                format!("pod-ns-{pod_ns}-{}", pod.name),
                                ns_col,
                                pod_ns,
                                cx,
                            ))
                            .child(
                                TableCell::new()
                                    .w(status)
                                    .flex_shrink_0()
                                    .child(status_pill(pod.status.clone(), phase_color)),
                            )
                            .child(
                                TableCell::new().w(restarts).flex_shrink_0().child(
                                    div()
                                        .font_family("monospace")
                                        .text_color(if pod.restarts > 0 {
                                            theme.warning
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(pod.restarts.to_string()),
                                ),
                            )
                    }),
                    cx,
                )
            }
            Self::Deployments(items) => {
                let ns_col = px(148.);
                let pods_col = px(96.);
                let replicas_col = px(88.);
                let age_col = px(84.);
                let conditions_col = px(188.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(query) || item.namespace.contains(query))
                    .collect();
                sort_deployments(&mut visible, sort);
                sortable_table(
                    ResourceKind::Deployments,
                    sort,
                    "Deployments in the selected scope",
                    "No deployments in this scope.",
                    items.is_empty(),
                    &[
                        SortableColumn::asc("Namespace", ns_col),
                        SortableColumn::desc("Pods", pods_col),
                        SortableColumn::desc("Replicas", replicas_col),
                        SortableColumn::asc("Age", age_col),
                        SortableColumn::asc("Conditions", conditions_col),
                    ],
                    visible.into_iter().map(|item| {
                        let name = item.name.clone();
                        let dep_ns = item.namespace.clone();
                        let click_ns = dep_ns.clone();
                        let is_selected = deployment == Some(name.as_str());
                        let ready_color = if item.desired_replicas == 0 {
                            theme.muted_foreground
                        } else if item.ready_replicas >= item.desired_replicas
                            && item.available_replicas >= item.desired_replicas
                        {
                            theme.success
                        } else if item.ready_replicas == 0 {
                            theme.danger
                        } else {
                            theme.warning
                        };
                        let age = item
                            .creation_timestamp
                            .as_deref()
                            .and_then(lente_kube::generic_resources::format_age_from_rfc3339)
                            .unwrap_or_else(|| "—".to_owned());
                        TableRow::new()
                            .when(is_selected, |row| row.bg(theme.primary.opacity(0.13)))
                            .child(name_cell(
                                row_button(
                                    SharedString::from(format!("deployment-{dep_ns}-{name}")),
                                    name.clone(),
                                    format!(
                                        "Open deployment {name}, {} of {} replicas ready",
                                        item.ready_replicas, item.desired_replicas,
                                    ),
                                    is_selected,
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.open_deployment(&name, Some(&click_ns), window, cx);
                                    },
                                )),
                            ))
                            .child(namespace_cell(
                                format!("dep-ns-{dep_ns}-{}", item.name),
                                ns_col,
                                dep_ns,
                                cx,
                            ))
                            .child(
                                TableCell::new()
                                    .w(pods_col)
                                    .flex_shrink_0()
                                    .child(status_pill(
                                        format!(
                                            "{}/{}",
                                            item.ready_replicas, item.desired_replicas
                                        ),
                                        ready_color,
                                    )),
                            )
                            .child(mono_cell(replicas_col, item.desired_replicas.to_string()))
                            .child(mono_cell(age_col, age))
                            .child(
                                TableCell::new().w(conditions_col).flex_shrink_0().child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .overflow_hidden()
                                        .children(item.conditions.iter().take(2).map(|cond| {
                                            let tone = match cond.as_str() {
                                                "Available" => theme.success,
                                                "Progressing" => theme.info,
                                                _ => theme.warning,
                                            };
                                            badge(cond.clone(), tone)
                                        })),
                                ),
                            )
                    }),
                    cx,
                )
            }
            Self::Services(items) => {
                let ns_col = px(140.);
                let service_type = px(116.);
                let cluster_ip = px(132.);
                let ports = px(150.);
                let external_ip = px(136.);
                let selector_col = px(176.);
                let age_col = px(76.);
                let status_col = px(92.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(query) || item.namespace.contains(query))
                    .collect();
                sort_services(&mut visible, sort);
                sortable_table(
                    ResourceKind::Services,
                    sort,
                    "Services in the selected scope",
                    "No services in this scope.",
                    items.is_empty(),
                    &[
                        SortableColumn::asc("Namespace", ns_col),
                        SortableColumn::asc("Type", service_type),
                        SortableColumn::asc("Cluster IP", cluster_ip),
                        SortableColumn::asc("Ports", ports),
                        SortableColumn::asc("External IP", external_ip),
                        SortableColumn::asc("Selector", selector_col),
                        SortableColumn::asc("Age", age_col),
                        SortableColumn::asc("Status", status_col),
                    ],
                    visible.into_iter().map(|item| {
                        let selection = item.clone();
                        let svc_ns = item.namespace.clone();
                        let has_uid = item.uid.as_deref().is_some_and(|uid| !uid.is_empty());
                        let is_selected =
                            service.is_some_and(|current| same_service(current, item));
                        let type_color = match item.service_type.as_str() {
                            "LoadBalancer" => theme.primary,
                            "NodePort" => theme.warning,
                            "ExternalName" => theme.info,
                            _ => theme.muted_foreground,
                        };
                        let ext_ips = if item.external_ips.is_empty() {
                            "—".to_owned()
                        } else {
                            item.external_ips.join(", ")
                        };
                        let selector_text = if item.selector.is_empty() {
                            "—".to_owned()
                        } else {
                            item.selector
                                .iter()
                                .take(2)
                                .map(|(k, v)| format!("{k}={v}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        let age = item
                            .creation_timestamp
                            .as_deref()
                            .and_then(lente_kube::generic_resources::format_age_from_rfc3339)
                            .unwrap_or_else(|| "—".to_owned());
                        let status_text = if item.status.is_empty() {
                            "Active".to_owned()
                        } else {
                            item.status.clone()
                        };
                        let status_tone = if status_text == "Active" {
                            theme.success
                        } else {
                            theme.warning
                        };
                        TableRow::new()
                            .when(is_selected, |row| row.bg(theme.primary.opacity(0.13)))
                            .child(name_cell(
                                row_button(
                                    SharedString::from(format!("service-{svc_ns}-{}", item.name)),
                                    item.name.clone(),
                                    if has_uid {
                                        format!("Open Service {}, {}", item.name, item.service_type)
                                    } else {
                                        format!(
                                            "Service {} details unavailable without a UID",
                                            item.name
                                        )
                                    },
                                    is_selected,
                                    !has_uid,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.open_service(&selection, window, cx);
                                    },
                                )),
                            ))
                            .child(namespace_cell(
                                format!("svc-ns-{svc_ns}-{}", item.name),
                                ns_col,
                                svc_ns,
                                cx,
                            ))
                            .child(
                                TableCell::new()
                                    .w(service_type)
                                    .flex_shrink_0()
                                    .child(badge(item.service_type.clone(), type_color)),
                            )
                            .child(mono_cell(cluster_ip, service_address(item).to_owned()))
                            .child(mono_cell(ports, service_ports(&item.ports)))
                            .child(mono_cell(external_ip, ext_ips))
                            .child(cell(
                                selector_col,
                                div()
                                    .truncate()
                                    .font_family("monospace")
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(selector_text),
                            ))
                            .child(mono_cell(age_col, age))
                            .child(
                                TableCell::new()
                                    .w(status_col)
                                    .flex_shrink_0()
                                    .child(status_pill(status_text, status_tone)),
                            )
                    }),
                    cx,
                )
            }
            Self::Namespaces(items) => {
                let phase = px(140.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(query))
                    .collect();
                sort_namespaces(&mut visible, sort);
                sortable_table(
                    ResourceKind::Namespaces,
                    sort,
                    "Namespaces in the selected context",
                    "No namespaces in this context.",
                    items.is_empty(),
                    &[SortableColumn::asc("Phase", phase)],
                    visible.into_iter().map(|item| {
                        let name = item.name.clone();
                        let current = name == namespace;
                        let scope = if current { ", current namespace" } else { "" };
                        let phase_color = match item.phase.as_str() {
                            "Active" => theme.success,
                            "Terminating" => theme.warning,
                            _ => theme.muted_foreground,
                        };
                        TableRow::new()
                            .when(current, |row| row.bg(theme.primary.opacity(0.13)))
                            .child(name_cell(
                                row_button(
                                    SharedString::from(format!("namespace-{name}")),
                                    name.clone(),
                                    format!("Use namespace {name}, {}{scope}", item.phase),
                                    current,
                                    namespace_override(&name) != Ok(Some(name.as_str())),
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.use_namespace(&name, window, cx);
                                    },
                                )),
                            ))
                            .child(
                                TableCell::new()
                                    .w(phase)
                                    .flex_shrink_0()
                                    .child(status_pill(item.phase.clone(), phase_color)),
                            )
                    }),
                    cx,
                )
            }
            Self::Events(scope, items) => {
                let event_namespace = px(150.);
                let reason = px(180.);
                let object = px(185.);
                let message = px(310.);
                let time = px(195.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| event_matches(item, query))
                    .collect();
                sort_events(&mut visible, sort);
                sortable_table(
                    ResourceKind::Events,
                    sort,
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
                        SortableColumn::asc("Namespace", event_namespace),
                        SortableColumn::asc("Reason", reason),
                        SortableColumn::asc("Object", object),
                        SortableColumn::asc("Message", message),
                        SortableColumn::desc("Time", time),
                    ],
                    visible.into_iter().map(|item| {
                        let is_warning = item.event_type.eq_ignore_ascii_case("Warning");
                        let reason_color = if is_warning {
                            theme.warning
                        } else {
                            theme.success
                        };
                        TableRow::new()
                            .when(is_warning, |row| row.bg(theme.warning.opacity(0.06)))
                            .child(name_cell(div().truncate().child(item.name.clone())))
                            .child(namespace_cell(
                                format!("event-ns-{}-{}", item.namespace, item.name),
                                event_namespace,
                                item.namespace.clone(),
                                cx,
                            ))
                            .child(
                                TableCell::new()
                                    .w(reason)
                                    .flex_shrink_0()
                                    .child(status_pill(event_reason(item), reason_color)),
                            )
                            .child(mono_cell(
                                object,
                                format!("{} {}", item.object_kind, item.object_name),
                            ))
                            .child(cell(message, item.message.clone()))
                            .child(mono_cell(time, item.time.clone()))
                    }),
                    cx,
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

pub(super) fn pod_phase_color(status: &str, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        "Running" | "Succeeded" | "Completed" => theme.success,
        "Unknown" => theme.muted_foreground,
        "Failed"
        | "Error"
        | "CrashLoopBackOff"
        | "ImagePullBackOff"
        | "ErrImagePull"
        | "OOMKilled"
        | "Evicted"
        | "CreateContainerConfigError"
        | "InvalidImageName" => theme.danger,
        _ => theme.warning,
    }
}

pub(super) fn row_button(
    id: impl Into<ElementId>,
    label: String,
    accessibility_label: String,
    selected: bool,
    disabled: bool,
) -> Button {
    Button::new(id)
        .ghost()
        .w_full()
        .min_w_0()
        .justify_start()
        .selected(selected)
        .disabled(disabled)
        .accessibility_label(accessibility_label)
        .child(
            div()
                .w_full()
                .min_w_0()
                .truncate()
                .when(selected, |text| text.font_semibold())
                .child(label),
        )
}

pub(super) fn status_pill(label: impl Into<SharedString>, color: Hsla) -> Div {
    let label = label.into();
    div().flex().min_w_0().items_center().child(
        div()
            .flex()
            .max_w_full()
            .min_w_0()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_0p5()
            .rounded_full()
            .bg(color.opacity(0.14))
            .border_1()
            .border_color(color.opacity(0.28))
            .text_xs()
            .font_medium()
            .child(div().size_1p5().flex_shrink_0().rounded_full().bg(color))
            .child(div().min_w_0().truncate().child(label)),
    )
}

pub(super) fn badge(label: impl Into<SharedString>, color: Hsla) -> Div {
    let label = label.into();
    div().flex().min_w_0().items_center().child(
        div()
            .flex()
            .max_w_full()
            .min_w_0()
            .items_center()
            .px_2()
            .py_0p5()
            .rounded_md()
            .bg(color.opacity(0.13))
            .border_1()
            .border_color(color.opacity(0.25))
            .text_xs()
            .font_medium()
            .child(div().min_w_0().truncate().child(label)),
    )
}

pub(super) fn name_cell(value: impl IntoElement) -> TableCell {
    TableCell::new().flex_1().min_w_0().child(value)
}

fn namespace_cell(
    id: String,
    width: Pixels,
    namespace: String,
    cx: &Context<Browser>,
) -> TableCell {
    let accent = cx.theme().primary;
    let target = namespace.clone();
    cell(
        width,
        Button::new(SharedString::from(id))
            .ghost()
            .h_6()
            .px_1()
            .justify_start()
            .accessibility_label(format!("Filter to namespace {namespace}"))
            .child(div().truncate().text_color(accent).child(namespace))
            .on_click(cx.listener(move |this, _, window, cx| {
                if namespace_override(&target) == Ok(Some(target.as_str())) {
                    this.set_namespace(Some(&target), window, cx);
                }
            })),
    )
}

pub(super) fn cell(width: Pixels, value: impl IntoElement) -> TableCell {
    TableCell::new()
        .w(width)
        .flex_shrink_0()
        .child(div().min_w_0().truncate().child(value))
}

pub(super) fn mono_cell(width: Pixels, value: String) -> TableCell {
    TableCell::new().w(width).flex_shrink_0().child(
        div()
            .min_w_0()
            .truncate()
            .font_family("monospace")
            .child(value),
    )
}

#[derive(Clone, Copy)]
pub(super) struct SortableColumn {
    pub(super) label: &'static str,
    pub(super) width: Pixels,
    pub(super) sortable: bool,
    pub(super) default_direction: SortDirection,
}

impl SortableColumn {
    pub(super) const fn asc(label: &'static str, width: Pixels) -> Self {
        Self {
            label,
            width,
            sortable: true,
            default_direction: SortDirection::Ascending,
        }
    }

    pub(super) const fn desc(label: &'static str, width: Pixels) -> Self {
        Self {
            label,
            width,
            sortable: true,
            default_direction: SortDirection::Descending,
        }
    }

    pub(super) const fn fixed(label: &'static str, width: Pixels) -> Self {
        Self {
            label,
            width,
            sortable: false,
            default_direction: SortDirection::Ascending,
        }
    }
}

fn sort_header_button(
    kind: ResourceKind,
    column_index: usize,
    label: &'static str,
    default_direction: SortDirection,
    active_sort: TableSort,
    cx: &Context<Browser>,
) -> Button {
    let theme = cx.theme();
    let is_active = active_sort.column == column_index;
    let icon = if is_active {
        match active_sort.direction {
            SortDirection::Ascending => IconName::ArrowUp,
            SortDirection::Descending => IconName::ArrowDown,
        }
    } else {
        IconName::ChevronsUpDown
    };
    let a11y = if is_active {
        format!(
            "Sort by {label}, currently {}",
            active_sort.direction.label()
        )
    } else {
        format!("Sort by {label}")
    };
    Button::new(("sort-column", (kind as usize) * 32 + column_index))
        .ghost()
        .h_6()
        .px_1()
        .justify_start()
        .accessibility_label(a11y)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_xs()
                .font_semibold()
                .text_color(if is_active {
                    theme.primary
                } else {
                    theme.table_head_foreground
                })
                .child(label)
                .child(
                    div()
                        .flex()
                        .text_color(if is_active {
                            theme.primary
                        } else {
                            theme.muted_foreground.opacity(0.6)
                        })
                        .child(icon),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_table_sort(kind, column_index, default_direction, cx);
        }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn sortable_table(
    kind: ResourceKind,
    active_sort: TableSort,
    label: &'static str,
    empty: &'static str,
    is_empty: bool,
    columns: &[SortableColumn],
    rows: impl Iterator<Item = TableRow>,
    cx: &Context<Browser>,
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
        .fold(px(140.), |total, column| total + column.width);
    Table::new()
        .min_w(min_width)
        .accessibility_label(label)
        .child(
            TableHeader::new().child(
                TableRow::new()
                    .child(
                        TableHead::new()
                            .flex_1()
                            .min_w_0()
                            .child(sort_header_button(
                                kind,
                                0,
                                "Name",
                                SortDirection::Ascending,
                                active_sort,
                                cx,
                            )),
                    )
                    .children(columns.iter().enumerate().map(|(offset, column)| {
                        let column_index = offset + 1;
                        let head = TableHead::new().w(column.width).flex_shrink_0();
                        if column.sortable {
                            head.child(sort_header_button(
                                kind,
                                column_index,
                                column.label,
                                column.default_direction,
                                active_sort,
                                cx,
                            ))
                        } else {
                            head.child(column.label)
                        }
                    })),
            ),
        )
        .child(TableBody::new().children(rows))
        .into_any_element()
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
