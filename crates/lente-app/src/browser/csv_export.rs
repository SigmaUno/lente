use std::{
    io::{self, Write},
    path::Path,
};

use gpui_kit::component::{Disableable, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    application_groups::ApplicationGrouping, node_inventory::NodeSummary,
    resource_metrics::ResourceMetric,
};

use super::{
    Browser, BrowserView, applications, file_export,
    metrics::{MetricsKind, mebibytes, millicores},
    node_view::{self, NodeView},
    resources::{
        EventScope, ResourceKind, Resources, event_matches, event_reason, search_query,
        service_address, service_ports,
    },
    table_sort::{
        TableSort, sort_deployments, sort_events, sort_metrics, sort_namespaces, sort_nodes,
        sort_pods, sort_services,
    },
};

#[derive(Default)]
pub(super) struct CsvExport {
    task: Option<Task<()>>,
    notice: Option<Result<usize, &'static str>>,
}

impl CsvExport {
    pub(super) fn notice(&self) -> Option<AnyElement> {
        self.notice.map(|result| match result {
            Ok(rows) => Alert::info(
                "csv-export-saved",
                format!("CSV saved. {rows} rows exported."),
            )
            .into_any_element(),
            Err(message) => Alert::error("csv-export-failed", message)
                .title("Could not export CSV")
                .into_any_element(),
        })
    }
}

impl Browser {
    fn csv_export_available(&self, cx: &Context<Self>) -> bool {
        !self.node_actions.drain_scope_locked()
            && match &self.view {
                BrowserView::Ready(Resources::Pods(watch)) => watch.snapshot().is_some(),
                BrowserView::Ready(Resources::Events(..)) => !self.events_refresh.is_stale(),
                BrowserView::Ready(_)
                | BrowserView::Metrics(Ok(_))
                | BrowserView::Nodes(NodeView::Rows(_)) => true,
                BrowserView::Applications(grouping) => {
                    self.effective_namespace.as_deref() == Some(grouping.namespace.as_str())
                        && applications::export_coverage(
                            grouping,
                            &search_query(&self.search_input.read(cx).value()),
                        )
                        .is_some()
                }
                _ => false,
            }
    }

    pub(super) fn csv_export_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let exporting = self.csv_export.task.is_some();
        Button::new("export-resource-csv")
            .label(if exporting {
                "Exporting…"
            } else {
                "Export CSV…"
            })
            .disabled(!self.csv_export_available(cx) || exporting)
            .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx)))
    }

    fn export_csv(&mut self, cx: &mut Context<Self>) {
        if self.csv_export.task.is_some() || !self.csv_export_available(cx) {
            return;
        }
        let Some(context) = self.context.as_deref() else {
            return;
        };
        let filter = search_query(&self.search_input.read(cx).value());
        let namespace = self.effective_namespace.as_deref();
        let sort = self.table_sort(self.kind);
        let snapshot = match &self.view {
            BrowserView::Ready(resources) => {
                Snapshot::from_resources_sorted(resources, context, namespace, filter, Some(sort))
            }
            BrowserView::Metrics(Ok(samples)) => Snapshot::from_metrics_sorted(
                self.metrics_kind,
                samples,
                context,
                namespace,
                filter,
                Some(sort),
            ),
            BrowserView::Nodes(NodeView::Rows(nodes)) => Some(Snapshot::from_nodes_sorted(
                nodes,
                context,
                filter,
                Some(sort),
            )),
            BrowserView::Applications(grouping) => {
                Snapshot::from_applications(grouping, context, namespace, filter)
            }
            _ => None,
        };
        let Some(snapshot) = snapshot else { return };
        let file_name = format!(
            "{}.csv",
            snapshot.kind.to_ascii_lowercase().replace(' ', "-")
        );
        let saving = file_export::pick_new(cx, &file_name, move |path| {
            snapshot.save_new(path)?;
            Ok(snapshot.rows.len())
        });
        self.csv_export.notice = None;
        self.csv_export.task = Some(cx.spawn(async move |this, cx| {
            let notice = saving.await;
            let _ = this.update(cx, |this, cx| {
                this.csv_export.task = None;
                this.csv_export.notice = notice;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

struct Snapshot {
    context: String,
    namespace: Option<String>,
    kind: &'static str,
    filter: String,
    columns: &'static [&'static str],
    rows: Vec<Vec<String>>,
}

impl Snapshot {
    #[cfg(test)]
    fn from_resources(
        resources: &Resources,
        context: &str,
        namespace: Option<&str>,
        filter: String,
    ) -> Option<Self> {
        Self::from_resources_sorted(resources, context, namespace, filter, None)
    }

    fn from_resources_sorted(
        resources: &Resources,
        context: &str,
        namespace: Option<&str>,
        filter: String,
        sort: Option<TableSort>,
    ) -> Option<Self> {
        let (kind, namespace, columns, rows): (_, _, &'static [&'static str], _) = match resources {
            Resources::Pods(watch) => {
                let mut visible: Vec<_> = watch
                    .snapshot()?
                    .iter()
                    .filter(|pod| pod.name.contains(&filter))
                    .collect();
                if let Some(sort) = sort {
                    sort_pods(&mut visible, sort);
                }
                (
                    "Pods",
                    Some(namespace?),
                    &["Name", "Status", "Restarts"],
                    visible
                        .into_iter()
                        .map(|pod| {
                            vec![
                                pod.name.clone(),
                                pod.status.clone(),
                                pod.restarts.to_string(),
                            ]
                        })
                        .collect(),
                )
            }
            Resources::Deployments(items) => {
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(&filter))
                    .collect();
                if let Some(sort) = sort {
                    sort_deployments(&mut visible, sort);
                }
                (
                    "Deployments",
                    Some(namespace?),
                    &["Name", "Desired", "Ready", "Available"],
                    visible
                        .into_iter()
                        .map(|item| {
                            vec![
                                item.name.clone(),
                                item.desired_replicas.to_string(),
                                item.ready_replicas.to_string(),
                                item.available_replicas.to_string(),
                            ]
                        })
                        .collect(),
                )
            }
            Resources::Services(items) => {
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(&filter))
                    .collect();
                if let Some(sort) = sort {
                    sort_services(&mut visible, sort);
                }
                (
                    "Services",
                    Some(namespace?),
                    &["Name", "Type", "Address", "Ports"],
                    visible
                        .into_iter()
                        .map(|item| {
                            vec![
                                item.name.clone(),
                                item.service_type.clone(),
                                service_address(item).into(),
                                service_ports(&item.ports),
                            ]
                        })
                        .collect(),
                )
            }
            Resources::Namespaces(items) => {
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(&filter))
                    .collect();
                if let Some(sort) = sort {
                    sort_namespaces(&mut visible, sort);
                }
                (
                    "Namespaces",
                    None,
                    &["Name", "Phase"],
                    visible
                        .into_iter()
                        .map(|item| vec![item.name.clone(), item.phase.clone()])
                        .collect(),
                )
            }
            Resources::Events(scope, items) => {
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| event_matches(item, &filter))
                    .collect();
                if let Some(sort) = sort
                    && sort != TableSort::default_for(ResourceKind::Events)
                {
                    sort_events(&mut visible, sort);
                }
                (
                    "Events",
                    match scope {
                        EventScope::ActiveNamespace => Some(namespace?),
                        EventScope::AllNamespaces => None,
                    },
                    &["Name", "Event namespace", "Reason", "Object", "Time"],
                    visible
                        .into_iter()
                        .map(|item| {
                            vec![
                                item.name.clone(),
                                item.namespace.clone(),
                                event_reason(item),
                                format!("{} {}", item.object_kind, item.object_name),
                                item.time.clone(),
                            ]
                        })
                        .collect(),
                )
            }
        };
        Some(Self {
            context: context.into(),
            namespace: namespace.map(str::to_owned),
            kind,
            filter,
            columns,
            rows,
        })
    }

    fn from_applications(
        grouping: &ApplicationGrouping,
        context: &str,
        namespace: Option<&str>,
        filter: String,
    ) -> Option<Self> {
        if namespace != Some(grouping.namespace.as_str()) {
            return None;
        }
        let (coverage, unavailable) = applications::export_coverage(grouping, &filter)?;
        let mut rows = Vec::new();
        for (heading, members) in applications::visible_sections(grouping, &filter) {
            for member in members {
                let (name, kind, summary) = applications::member_fields(member);
                rows.push(vec![
                    heading.clone(),
                    name.into(),
                    kind.into(),
                    summary,
                    coverage.into(),
                    unavailable.clone(),
                ]);
            }
        }
        Some(Self {
            context: context.into(),
            namespace: Some(grouping.namespace.clone()),
            kind: "Applications",
            filter,
            columns: &[
                "Group",
                "Name",
                "Kind",
                "Summary",
                "Coverage",
                "Unavailable inventory",
            ],
            rows,
        })
    }

    #[cfg(test)]
    fn from_nodes(nodes: &[NodeSummary], context: &str, filter: String) -> Self {
        Self::from_nodes_sorted(nodes, context, filter, None)
    }

    fn from_nodes_sorted(
        nodes: &[NodeSummary],
        context: &str,
        filter: String,
        sort: Option<TableSort>,
    ) -> Self {
        let mut visible: Vec<_> = nodes
            .iter()
            .filter(|node| node_view::matches_node(node, &filter))
            .collect();
        if let Some(sort) = sort {
            sort_nodes(&mut visible, sort);
        }
        let rows = visible
            .into_iter()
            .map(|node| node_view::row_values(node, "").map(str::to_owned).into())
            .collect();
        Self {
            context: context.into(),
            namespace: None,
            kind: "Nodes",
            filter,
            columns: &node_view::COLUMNS,
            rows,
        }
    }

    #[cfg(test)]
    fn from_metrics(
        kind: MetricsKind,
        samples: &[ResourceMetric],
        context: &str,
        namespace: Option<&str>,
        filter: String,
    ) -> Option<Self> {
        Self::from_metrics_sorted(kind, samples, context, namespace, filter, None)
    }

    fn from_metrics_sorted(
        kind: MetricsKind,
        samples: &[ResourceMetric],
        context: &str,
        namespace: Option<&str>,
        filter: String,
        sort: Option<TableSort>,
    ) -> Option<Self> {
        let (kind, namespace) = match kind {
            MetricsKind::Pod => ("Pod metrics", Some(namespace?.to_owned())),
            MetricsKind::Node => ("Node metrics", None),
        };
        let mut visible: Vec<_> = samples
            .iter()
            .filter(|sample| sample.name.contains(&filter))
            .collect();
        if let Some(sort) = sort {
            sort_metrics(&mut visible, sort);
        }
        let rows = visible
            .into_iter()
            .map(|sample| {
                vec![
                    sample.name.clone(),
                    millicores(sample.usage.cpu_nanocores),
                    mebibytes(sample.usage.memory_bytes),
                    sample.timestamp.to_string(),
                    sample.window.clone(),
                ]
            })
            .collect();
        Some(Self {
            context: context.into(),
            namespace,
            kind,
            filter,
            columns: &[
                "Name",
                "CPU (mCPU)",
                "Memory (MiB)",
                "Observed (UTC)",
                "Window",
            ],
            rows,
        })
    }

    fn write(&self, mut writer: impl Write) -> io::Result<()> {
        const PREFIX: [&str; 5] = ["Context", "Scope", "Namespace", "Resource kind", "Filter"];
        record(
            &mut writer,
            PREFIX.into_iter().chain(self.columns.iter().copied()),
        )?;
        let scope = match (self.namespace.is_some(), self.kind) {
            (true, _) => "Namespace",
            (false, "Events") => EventScope::AllNamespaces.label(),
            (false, _) => "Cluster",
        };
        let captured: [&str; 5] = [
            &self.context,
            scope,
            self.namespace.as_deref().unwrap_or(""),
            self.kind,
            &self.filter,
        ];
        for row in &self.rows {
            record(
                &mut writer,
                captured.into_iter().chain(row.iter().map(String::as_str)),
            )?;
        }
        writer.flush()
    }

    fn save_new(&self, path: &Path) -> io::Result<()> {
        file_export::save_new(path, |file| self.write(io::BufWriter::new(file)))
    }
}

pub(super) fn record<'a>(
    writer: &mut impl Write,
    fields: impl IntoIterator<Item = &'a str>,
) -> io::Result<()> {
    for (index, value) in fields.into_iter().enumerate() {
        if index > 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(b"\"")?;
        let tail = value
            .trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}');
        let leading = &value[..value.len() - tail.len()];
        if leading.contains(['\t', '\r', '\n'])
            || tail.starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
        {
            writer.write_all(b"'")?;
        }
        writer.write_all(value.replace('"', "\"\"").as_bytes())?;
        writer.write_all(b"\"")?;
    }
    writer.write_all(b"\r\n")
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{self, ErrorKind, Write},
        time::SystemTime,
    };

    use lente_kube::{
        application_groups::{
            ApplicationGroup, ApplicationGrouping, ApplicationKey, ApplicationResource,
            ApplicationWorkload, ApplicationWorkloadKind,
        },
        node_inventory::{NodeReadyState, NodeSummary},
        resource_metrics::{ResourceMetric, ResourceUsage},
        resources::{
            DeploymentSummary, EventSummary, NamespaceSummary, ResourceListError,
            ServicePortSummary, ServiceSummary,
        },
    };

    use super::{EventScope, MetricsKind, Resources, Snapshot, record, search_query};

    fn csv(snapshot: &Snapshot) -> String {
        let mut bytes = Vec::new();
        snapshot.write(&mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn captures_filtered_visible_fields_and_scope_before_picker() {
        let mut resources = Resources::Services(vec![
            ServiceSummary {
                name: "web".into(),
                namespace: "team".into(),
                uid: Some("hidden-uid".into()),
                service_type: "ClusterIP".into(),
                cluster_ip: Some("None".into()),
                external_name: None,
                ports: vec![
                    ServicePortSummary {
                        port: 80,
                        protocol: "TCP".into(),
                        node_port: Some(30080),
                    },
                    ServicePortSummary {
                        port: 53,
                        protocol: "UDP".into(),
                        node_port: None,
                    },
                ],
                ..Default::default()
            },
            ServiceSummary {
                name: "other".into(),
                namespace: "team".into(),
                uid: None,
                service_type: "ClusterIP".into(),
                cluster_ip: None,
                external_name: None,
                ports: vec![],
                ..Default::default()
            },
        ]);
        let snapshot =
            Snapshot::from_resources(&resources, "=context", Some("team"), search_query(" WEB "))
                .unwrap();
        if let Resources::Services(rows) = &mut resources {
            rows.clear();
        }
        assert_eq!(
            csv(&snapshot),
            concat!(
                "\"Context\",\"Scope\",\"Namespace\",\"Resource kind\",\"Filter\",\"Name\",\"Type\",\"Address\",\"Ports\"\r\n",
                "\"'=context\",\"Namespace\",\"team\",\"Services\",\"web\",\"web\",\"ClusterIP\",\"Headless\",\"80/TCP (node 30080), 53/UDP\"\r\n",
            )
        );
        let empty =
            Snapshot::from_resources(&resources, "test", Some("team"), "web".into()).unwrap();
        assert_eq!(csv(&empty).lines().count(), 1);
    }

    #[test]
    fn events_filter_by_object_name_and_leave_out_free_form_messages() {
        let event = EventSummary {
            name: "event-xyz".into(),
            namespace: "team".into(),
            reason: "Scheduled".into(),
            event_type: "Normal".into(),
            object_name: "web".into(),
            object_kind: "Pod".into(),
            message: "sensitive-fixture-message".into(),
            time: "2026-11-30T12:00:00Z".into(),
        };
        let resources = Resources::Events(EventScope::ActiveNamespace, vec![event.clone()]);
        let snapshot =
            Snapshot::from_resources(&resources, "test", Some("team"), "web".into()).unwrap();
        let output = csv(&snapshot);
        assert!(output.contains("\"test\",\"Namespace\",\"team\",\"Events\",\"web\",\"event-xyz\",\"team\",\"Normal · Scheduled\",\"Pod web\""));
        assert!(!output.contains("sensitive-fixture-message"));
        assert!(!output.contains("\"Message\""));
        let other = EventSummary {
            namespace: "other-team".into(),
            ..event.clone()
        };
        let resources = Resources::Events(EventScope::AllNamespaces, vec![other, event]);
        let snapshot =
            Snapshot::from_resources(&resources, "test", Some("team"), "web".into()).unwrap();
        let output = csv(&snapshot);
        let rows: Vec<_> = output.lines().skip(1).collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with(
            "\"test\",\"All namespaces\",\"\",\"Events\",\"web\",\"event-xyz\",\"other-team\""
        ));
        assert!(rows[1].starts_with(
            "\"test\",\"All namespaces\",\"\",\"Events\",\"web\",\"event-xyz\",\"team\""
        ));
        assert!(!output.contains("sensitive-fixture-message"));
    }

    fn app_deployment(name: &str) -> ApplicationResource {
        ApplicationResource::Deployment {
            summary: DeploymentSummary {
                name: name.into(),
                namespace: "team".into(),
                desired_replicas: 3,
                ready_replicas: 2,
                available_replicas: 1,
                ..Default::default()
            },
            uid: Some("hidden-deployment-uid".into()),
        }
    }

    fn app_service(name: &str) -> ApplicationResource {
        ApplicationResource::Service(ServiceSummary {
            name: name.into(),
            namespace: "team".into(),
            uid: Some("hidden-service-uid".into()),
            service_type: "ClusterIP".into(),
            cluster_ip: Some("None".into()),
            external_name: None,
            ports: vec![ServicePortSummary {
                port: 443,
                protocol: "TCP".into(),
                node_port: None,
            }],
            ..Default::default()
        })
    }

    const APPS_HEADER: &str = concat!(
        r#""Context","Scope","Namespace","Resource kind","Filter","Group","Name","Kind","Summary","Coverage","Unavailable inventory""#,
        "\r\n",
    );

    #[test]
    fn applications_export_freezes_visible_groups_in_table_order() {
        let mut grouping = ApplicationGrouping {
            namespace: "team".into(),
            groups: vec![
                ApplicationGroup {
                    key: ApplicationKey::PartOf("EdgeSuite".into()),
                    members: vec![app_deployment("worker"), app_service("edge-web")],
                },
                ApplicationGroup {
                    key: ApplicationKey::Name("another".into()),
                    members: vec![app_service("hidden"), app_service("edge-api")],
                },
                ApplicationGroup {
                    key: ApplicationKey::Name("hidden-group".into()),
                    members: vec![app_service("hidden-member")],
                },
            ],
            ungrouped: vec![
                app_service("edge-z"),
                app_service("hidden"),
                app_deployment("edge-a"),
            ],
            deployments_error: None,
            services_error: None,
            stateful_sets_error: None,
            daemon_sets_error: None,
        };
        let snapshot = Snapshot::from_applications(
            &grouping,
            "@fixture",
            Some("team"),
            search_query(" EDGE "),
        )
        .unwrap();
        grouping.groups.clear();
        grouping.ungrouped.clear();
        assert_eq!(
            csv(&snapshot),
            [
                APPS_HEADER,
                concat!(r#""'@fixture","Namespace","team","Applications","edge","app.kubernetes.io/part-of=EdgeSuite","worker","Deployment","2 of 3 replicas ready","Complete","""#, "\r\n"),
                concat!(r#""'@fixture","Namespace","team","Applications","edge","app.kubernetes.io/part-of=EdgeSuite","edge-web","Service","ClusterIP · Headless","Complete","""#, "\r\n"),
                concat!(r#""'@fixture","Namespace","team","Applications","edge","app.kubernetes.io/name=another","edge-api","Service","ClusterIP · Headless","Complete","""#, "\r\n"),
                concat!(r#""'@fixture","Namespace","team","Applications","edge","Ungrouped","edge-z","Service","ClusterIP · Headless","Complete","""#, "\r\n"),
                concat!(r#""'@fixture","Namespace","team","Applications","edge","Ungrouped","edge-a","Deployment","2 of 3 replicas ready","Complete","""#, "\r\n"),
            ].concat()
        );
        assert_eq!(
            csv(
                &Snapshot::from_applications(&grouping, "fixture", Some("team"), "edge".into())
                    .unwrap()
            ),
            APPS_HEADER
        );
    }

    #[test]
    fn applications_partial_export_names_missing_inventory_and_requires_visible_members() {
        for (deployments_missing, member, expected) in [
            (
                true,
                app_service("web"),
                concat!(
                    r#""fixture","Namespace","team","Applications","web","Ungrouped","web","Service","ClusterIP · Headless","Partial application results","Deployments unavailable""#,
                    "\r\n"
                ),
            ),
            (
                false,
                app_deployment("web"),
                concat!(
                    r#""fixture","Namespace","team","Applications","web","Ungrouped","web","Deployment","2 of 3 replicas ready","Partial application results","Services unavailable""#,
                    "\r\n"
                ),
            ),
        ] {
            let mut grouping = ApplicationGrouping {
                namespace: "team".into(),
                groups: vec![],
                ungrouped: vec![member],
                deployments_error: deployments_missing.then_some(ResourceListError::Connection),
                services_error: (!deployments_missing)
                    .then_some(ResourceListError::Timeout("services")),
                stateful_sets_error: None,
                daemon_sets_error: None,
            };
            let capture = |grouping: &ApplicationGrouping, namespace, filter: &str| {
                Snapshot::from_applications(grouping, "fixture", namespace, filter.into())
            };
            assert_eq!(
                csv(&capture(&grouping, Some("team"), "web").unwrap()),
                [APPS_HEADER, expected].concat()
            );
            assert!(capture(&grouping, Some("team"), "unmatched").is_none());
            assert!(capture(&grouping, Some("other"), "web").is_none());
            grouping.ungrouped.clear();
            assert!(capture(&grouping, Some("team"), "").is_none());
            grouping.deployments_error = Some(ResourceListError::Connection);
            grouping.services_error = Some(ResourceListError::Connection);
            grouping.stateful_sets_error = Some(ResourceListError::Connection);
            grouping.daemon_sets_error = Some(ResourceListError::Connection);
            assert!(capture(&grouping, Some("team"), "").is_none());
        }
    }

    #[test]
    fn applications_csv_includes_workloads_and_all_unavailable_inventories() {
        let workload = |kind, ready, desired| {
            ApplicationResource::Workload(ApplicationWorkload {
                kind,
                name: "agent".into(),
                namespace: "team".into(),
                uid: Some("hidden-uid".into()),
                ready,
                desired,
            })
        };
        let mut grouping = ApplicationGrouping {
            namespace: "team".into(),
            groups: vec![],
            ungrouped: vec![
                workload(ApplicationWorkloadKind::StatefulSet, None, Some(3)),
                workload(ApplicationWorkloadKind::DaemonSet, Some(0), Some(4)),
            ],
            deployments_error: Some(ResourceListError::Connection),
            services_error: None,
            stateful_sets_error: None,
            daemon_sets_error: None,
        };
        let export = |grouping: &ApplicationGrouping| {
            csv(&Snapshot::from_applications(grouping, "fixture", Some("team"), "".into()).unwrap())
        };
        assert_eq!(export(&grouping), [
            APPS_HEADER,
            concat!(r#""fixture","Namespace","team","Applications","","Ungrouped","agent","StatefulSet","3 replicas desired · readiness unreported","Partial application results","Deployments unavailable""#, "\r\n"),
            concat!(r#""fixture","Namespace","team","Applications","","Ungrouped","agent","DaemonSet","0 of 4 nodes ready","Partial application results","Deployments unavailable""#, "\r\n"),
        ].concat());

        grouping.ungrouped = vec![app_service("web")];
        grouping.stateful_sets_error = Some(ResourceListError::SnapshotTooLarge("statefulsets"));
        grouping.daemon_sets_error = Some(ResourceListError::Connection);
        assert_eq!(export(&grouping), [
            APPS_HEADER,
            concat!(r#""fixture","Namespace","team","Applications","","Ungrouped","web","Service","ClusterIP · Headless","Partial application results","Deployments unavailable · StatefulSets unavailable · DaemonSets unavailable""#, "\r\n"),
        ].concat());
    }

    #[test]
    fn nodes_export_captures_filtered_table_order_and_distinguishes_missing_fields() {
        let first = NodeSummary {
            name: "edge-z".into(),
            uid: "hidden-z-uid".into(),
            ready: NodeReadyState::NotReady,
            schedulable: false,
            kubelet_version: None,
            operating_system: Some("linux".into()),
            architecture: Some("arm64".into()),
            region: Some("—".into()),
            zone: None,
            node_pool: Some("pool, \"blue\"".into()),
        };
        let mut nodes = vec![
            first.clone(),
            NodeSummary {
                name: "other".into(),
                ..first
            },
            NodeSummary {
                name: "edge-a".into(),
                uid: "hidden-a-uid".into(),
                ready: NodeReadyState::Unknown,
                schedulable: true,
                kubelet_version: Some("=1+1".into()),
                operating_system: None,
                architecture: None,
                region: None,
                zone: Some("zone-a".into()),
                node_pool: Some("0".into()),
            },
        ];
        let snapshot = Snapshot::from_nodes(&nodes, "@fixture", search_query(" EDGE "));
        nodes.clear();
        let header = concat!(
            r#""Context","Scope","Namespace","Resource kind","Filter","Name","Readiness","Scheduling","Kubelet","OS","Architecture","Region","Zone","Node pool""#,
            "\r\n"
        );
        assert_eq!(
            csv(&snapshot),
            [
                header,
                concat!(r#""'@fixture","Cluster","","Nodes","edge","edge-z","Not ready","Unschedulable","","linux","arm64","—","","pool, ""blue""""#, "\r\n"),
                concat!(r#""'@fixture","Cluster","","Nodes","edge","edge-a","Unknown","Schedulable","'=1+1","","","","zone-a","0""#, "\r\n"),
            ].concat()
        );
        assert_eq!(
            csv(&Snapshot::from_nodes(&nodes, "fixture", "edge".into())),
            header
        );
    }

    #[test]
    fn node_metrics_export_uses_current_values_and_cluster_scope() {
        let metric = ResourceMetric {
            name: "node-a".into(),
            namespace: None,
            timestamp: SystemTime::UNIX_EPOCH.try_into().unwrap(),
            window: "15s".into(),
            usage: ResourceUsage {
                cpu_nanocores: 12_500_000,
                memory_bytes: 1_048_576,
            },
        };
        let snapshot = Snapshot::from_metrics(
            MetricsKind::Node,
            &[metric],
            "test",
            Some("irrelevant"),
            "node".into(),
        )
        .unwrap();
        let output = csv(&snapshot);
        assert!(output.contains("\"test\",\"Cluster\",\"\",\"Node metrics\",\"node\",\"node-a\",\"12.5\",\"1.00\",\"1970-01-01T00:00:00Z\",\"15s\""));
        assert!(!output.contains("irrelevant"));
    }

    #[test]
    fn quotes_delimiters_line_breaks_and_formula_like_cells() {
        let mut output = Vec::new();
        record(
            &mut output,
            [
                "ok,\"quoted\"",
                "two\r\nlines",
                "=SUM(1,2)",
                " +1",
                "-1",
                "@name",
                "\ttext",
                "\ntext",
                "\u{feff}＝formula",
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "\"ok,\"\"quoted\"\"\",\"two\r\nlines\",\"'=SUM(1,2)\",\"' +1\",\"'-1\",\"'@name\",\"'\ttext\",\"'\ntext\",\"'\u{feff}＝formula\"\r\n"
        );
    }

    fn fixture_snapshot() -> Snapshot {
        Snapshot::from_resources(
            &Resources::Namespaces(vec![NamespaceSummary {
                name: "team".into(),
                phase: "Active".into(),
            }]),
            "test",
            Some("irrelevant"),
            String::new(),
        )
        .unwrap()
    }

    #[test]
    fn saves_new_files_and_preserves_existing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("export.csv");
        let snapshot = fixture_snapshot();
        snapshot.save_new(&path).unwrap();
        let expected = csv(&snapshot);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(
            expected.contains("\"test\",\"Cluster\",\"\",\"Namespaces\",\"\",\"team\",\"Active\"")
        );
        fs::write(&path, "already here").unwrap();
        assert_eq!(
            snapshot.save_new(&path).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "already here");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(
            snapshot
                .save_new(&directory.path().join("missing/export.csv"))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound,
        );
    }

    #[cfg(unix)]
    #[test]
    fn existing_symlink_never_replaces_its_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let link = directory.path().join("export.csv");
        fs::write(&target, "existing data").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            fixture_snapshot().save_new(&link).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(target).unwrap(), "existing data");
    }

    #[test]
    fn propagates_flush_failures() {
        struct FailsOnFlush;
        impl Write for FailsOnFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("fixture flush error"))
            }
        }
        assert!(fixture_snapshot().write(FailsOnFlush).is_err());
    }

    #[test]
    fn exports_rows_in_active_table_sort_order() {
        use super::super::table_sort::{SortDirection, TableSort};
        let deployments = Resources::Deployments(vec![
            DeploymentSummary {
                name: "alpha".into(),
                namespace: "team".into(),
                desired_replicas: 1,
                ready_replicas: 1,
                available_replicas: 1,
                ..Default::default()
            },
            DeploymentSummary {
                name: "zeta".into(),
                namespace: "team".into(),
                desired_replicas: 5,
                ready_replicas: 5,
                available_replicas: 5,
                ..Default::default()
            },
        ]);
        let snapshot = Snapshot::from_resources_sorted(
            &deployments,
            "ctx",
            Some("team"),
            String::new(),
            Some(TableSort::new(3, SortDirection::Descending)),
        )
        .unwrap();
        assert_eq!(snapshot.rows[0][0], "zeta");
        assert_eq!(snapshot.rows[1][0], "alpha");
    }
}
