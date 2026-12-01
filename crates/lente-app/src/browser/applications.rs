use gpui_kit::component::{
    ActiveTheme, StyledExt,
    alert::Alert,
    table::{TableCell, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    application_groups::{
        ApplicationGrouping, ApplicationKey, ApplicationResource, ApplicationWorkloadKind,
    },
    deployment_details::DeploymentSelection,
    generic_resources::GenericObjectSummary,
    resources::{ResourceListError, ServiceSummary, valid_resource_uid},
};

use super::{
    Browser, BrowserView,
    deployment_panel::DeploymentTarget,
    resources::{ResourceKind, badge, cell, name_cell, row_button, service_address, table},
    service_panel::same_service,
};

pub(super) fn from_result(result: Result<ApplicationGrouping, ResourceListError>) -> BrowserView {
    result.map_or_else(BrowserView::ResourceError, BrowserView::Applications)
}

const PARTIAL_RESULTS: &str = "Partial application results";
fn inventory_failures(
    grouping: &ApplicationGrouping,
) -> impl Iterator<Item = (&'static str, &'static str, &ResourceListError)> {
    [
        (
            "application-deployments-error",
            "Deployments unavailable",
            &grouping.deployments_error,
        ),
        (
            "application-services-error",
            "Services unavailable",
            &grouping.services_error,
        ),
        (
            "application-statefulsets-error",
            "StatefulSets unavailable",
            &grouping.stateful_sets_error,
        ),
        (
            "application-daemonsets-error",
            "DaemonSets unavailable",
            &grouping.daemon_sets_error,
        ),
    ]
    .into_iter()
    .filter_map(|(id, label, error)| Some((id, label, error.as_ref()?)))
}

#[derive(Debug, PartialEq, Eq)]
enum Coverage {
    Complete,
    Partial,
    Unavailable,
}

impl Coverage {
    fn of(grouping: &ApplicationGrouping) -> Self {
        match inventory_failures(grouping).count() {
            0 => Self::Complete,
            4 => Self::Unavailable,
            _ => Self::Partial,
        }
    }

    fn empty_message(&self, had_members: bool) -> Option<&'static str> {
        match (self, had_members) {
            (Self::Unavailable, _) => None,
            (_, true) => Some("No available members match the search."),
            (Self::Partial, false) => Some("The available list returned no members."),
            (Self::Complete, false) => Some("No application members in this namespace."),
        }
    }
}

pub(super) fn export_coverage(
    grouping: &ApplicationGrouping,
    query: &str,
) -> Option<(&'static str, String)> {
    match Coverage::of(grouping) {
        Coverage::Complete => Some(("Complete", String::new())),
        Coverage::Partial
            if visible_sections(grouping, query)
                .any(|(_, mut members)| members.next().is_some()) =>
        {
            Some((
                PARTIAL_RESULTS,
                inventory_failures(grouping)
                    .map(|(_, label, _)| label)
                    .collect::<Vec<_>>()
                    .join(" · "),
            ))
        }
        Coverage::Partial | Coverage::Unavailable => None,
    }
}

pub(super) fn render(
    grouping: &ApplicationGrouping,
    query: &str,
    cx: &Context<Browser>,
) -> AnyElement {
    let coverage = Coverage::of(grouping);
    let heading = match coverage {
        Coverage::Complete => None,
        Coverage::Partial => Some(PARTIAL_RESULTS),
        Coverage::Unavailable => Some("Application lists unavailable"),
    };
    let sections: Vec<_> = visible_sections(grouping, query)
        .filter_map(|(heading, members)| section(heading, members, cx))
        .collect();
    let empty = if sections.is_empty() {
        let had_members = !grouping.ungrouped.is_empty()
            || grouping
                .groups
                .iter()
                .any(|group| !group.members.is_empty());
        coverage.empty_message(had_members)
    } else {
        None
    };

    div()
        .flex()
        .flex_col()
        .gap_3()
        .when_some(heading, |view, heading| {
            view.child(
                div()
                    .id("applications-coverage")
                    .role(Role::Status)
                    .font_semibold()
                    .child(heading),
            )
        })
        .children(
            inventory_failures(grouping)
                .map(|(id, label, error)| Alert::warning(id, error.to_string()).title(label)),
        )
        .when_some(empty, |view, message| {
            view.child(Alert::info("applications-empty", message))
        })
        .children(sections)
        .into_any_element()
}

fn label(key: &ApplicationKey) -> (&'static str, &str) {
    match key {
        ApplicationKey::PartOf(value) => ("app.kubernetes.io/part-of", value),
        ApplicationKey::Name(value) => ("app.kubernetes.io/name", value),
    }
}

fn name(member: &ApplicationResource) -> &str {
    match member {
        ApplicationResource::Deployment { summary, .. } => &summary.name,
        ApplicationResource::Service(summary) => &summary.name,
        ApplicationResource::Workload(workload) => &workload.name,
    }
}

pub(super) fn visible_sections<'a>(
    grouping: &'a ApplicationGrouping,
    query: &'a str,
) -> impl Iterator<Item = (String, impl Iterator<Item = &'a ApplicationResource>)> {
    grouping
        .groups
        .iter()
        .map(move |group| {
            let (key, value) = label(&group.key);
            (
                format!("{key}={value}"),
                matching_members(&group.members, Some(value), query),
            )
        })
        .chain(std::iter::once((
            "Ungrouped".into(),
            matching_members(&grouping.ungrouped, None, query),
        )))
}

fn matching_members<'a>(
    members: &'a [ApplicationResource],
    label_value: Option<&str>,
    query: &'a str,
) -> impl Iterator<Item = &'a ApplicationResource> {
    let group_matches = label_value.is_some_and(|value| value.to_ascii_lowercase().contains(query));
    members
        .iter()
        .filter(move |member| group_matches || name(member).contains(query))
}

pub(super) fn member_fields(member: &ApplicationResource) -> (&str, &'static str, String) {
    let (kind, summary) = match member {
        ApplicationResource::Deployment { summary, .. } => (
            "Deployment",
            format!(
                "{} of {} replicas ready",
                summary.ready_replicas, summary.desired_replicas
            ),
        ),
        ApplicationResource::Service(summary) => (
            "Service",
            format!("{} · {}", summary.service_type, service_address(summary)),
        ),
        ApplicationResource::Workload(workload) => {
            let (kind, units) = match workload.kind {
                ApplicationWorkloadKind::StatefulSet => ("StatefulSet", "replicas"),
                ApplicationWorkloadKind::DaemonSet => ("DaemonSet", "nodes"),
            };
            let summary = match (workload.ready, workload.desired) {
                (Some(ready), Some(desired)) => format!("{ready} of {desired} {units} ready"),
                (Some(ready), None) => format!("{ready} {units} ready · desired unreported"),
                (None, Some(desired)) => {
                    format!("{desired} {units} desired · readiness unreported")
                }
                (None, None) => "Readiness unreported".into(),
            };
            (kind, summary)
        }
    };
    (name(member), kind, summary)
}

enum MemberSelection {
    Deployment(DeploymentSelection),
    Service(ServiceSummary),
    Workload {
        kind: ApplicationWorkloadKind,
        object: GenericObjectSummary,
    },
}

impl MemberSelection {
    fn from_member(member: &ApplicationResource) -> Option<Self> {
        match member {
            ApplicationResource::Deployment { summary, uid } => {
                let uid = uid.as_deref().filter(|uid| valid_resource_uid(uid))?;
                Some(Self::Deployment(DeploymentSelection {
                    name: summary.name.clone(),
                    namespace: summary.namespace.clone(),
                    uid: uid.into(),
                }))
            }
            ApplicationResource::Service(summary) => {
                summary
                    .uid
                    .as_deref()
                    .filter(|uid| valid_resource_uid(uid))?;
                Some(Self::Service(summary.clone()))
            }
            ApplicationResource::Workload(workload) => {
                let uid = workload
                    .uid
                    .as_deref()
                    .filter(|uid| valid_resource_uid(uid))?;
                Some(Self::Workload {
                    kind: workload.kind,
                    object: GenericObjectSummary {
                        name: workload.name.clone(),
                        namespace: Some(workload.namespace.clone()),
                        uid: Some(uid.into()),
                    },
                })
            }
        }
    }

    fn namespace(&self) -> &str {
        match self {
            Self::Deployment(selection) => &selection.namespace,
            Self::Service(selection) => &selection.namespace,
            Self::Workload { object, .. } => object.namespace.as_deref().unwrap_or_default(),
        }
    }

    fn current_member<'a>(
        &self,
        grouping: &'a ApplicationGrouping,
    ) -> Option<&'a ApplicationResource> {
        if grouping.namespace != self.namespace() {
            return None;
        }
        grouping
            .groups
            .iter()
            .flat_map(|group| &group.members)
            .chain(&grouping.ungrouped)
            .find(|member| match (self, member) {
                (Self::Deployment(selection), ApplicationResource::Deployment { summary, uid }) => {
                    summary.name == selection.name
                        && summary.namespace == selection.namespace
                        && uid.as_deref() == Some(selection.uid.as_str())
                }
                (Self::Service(selection), ApplicationResource::Service(summary)) => {
                    same_service(selection, summary)
                }
                (Self::Workload { kind, object }, ApplicationResource::Workload(workload)) => {
                    *kind == workload.kind
                        && object.name == workload.name
                        && object.namespace.as_deref() == Some(workload.namespace.as_str())
                        && object.uid == workload.uid
                }
                _ => false,
            })
    }
}

impl Browser {
    fn open_application_member(
        &mut self,
        selection: &MemberSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.kind != ResourceKind::Applications
            || self.effective_namespace.as_deref() != Some(selection.namespace())
        {
            return;
        }
        let BrowserView::Applications(grouping) = &self.view else {
            return;
        };
        match (selection, selection.current_member(grouping)) {
            (
                MemberSelection::Deployment(selection),
                Some(ApplicationResource::Deployment { .. }),
            ) => {
                self.inspect_deployment(DeploymentTarget::Selected(selection.clone()), window, cx);
            }
            (MemberSelection::Service(_), Some(ApplicationResource::Service(summary))) => {
                self.inspect_service(summary.clone(), window, cx);
            }
            (
                MemberSelection::Workload { kind, object },
                Some(ApplicationResource::Workload(_)),
            ) => {
                self.inspect_application_workload(kind.resource(), object.clone(), window, cx);
            }
            _ => {}
        }
    }
}

fn section<'a>(
    heading: String,
    members: impl Iterator<Item = &'a ApplicationResource>,
    cx: &Context<Browser>,
) -> Option<AnyElement> {
    let mut members = members.peekable();
    members.peek()?;
    let theme = cx.theme();
    let kind_width = px(136.);
    let summary_width = px(245.);
    Some(
        div()
            .p_3()
            .rounded_lg()
            .bg(theme.sidebar)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(div().font_semibold().child(heading))
            .child(table(
                "Application members",
                "No members.",
                false,
                &[("Kind", kind_width), ("Summary", summary_width)],
                members.map(|member| {
                    let selection = MemberSelection::from_member(member);
                    let (name, kind, summary) = member_fields(member);
                    let can_open = selection.is_some();
                    let kind_color = match kind {
                        "Deployment" => theme.primary,
                        "Service" => theme.info,
                        "StatefulSet" => theme.warning,
                        "DaemonSet" => theme.success,
                        _ => theme.muted_foreground,
                    };
                    TableRow::new()
                        .child(name_cell(
                            row_button(
                                SharedString::from(format!("application-{kind}-{name}")),
                                name.to_owned(),
                                if can_open {
                                    format!("Open {kind} {name} details")
                                } else {
                                    format!("{kind} {name} details unavailable without a valid UID")
                                },
                                false,
                                !can_open,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if let Some(selection) = &selection {
                                        this.open_application_member(selection, window, cx);
                                    }
                                },
                            )),
                        ))
                        .child(
                            TableCell::new()
                                .w(kind_width)
                                .flex_shrink_0()
                                .child(badge(kind, kind_color)),
                        )
                        .child(cell(summary_width, summary))
                }),
            ))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use lente_kube::application_groups::ApplicationGroup;
    use lente_kube::{
        application_groups::ApplicationWorkload,
        resources::{DeploymentSummary, ServiceSummary},
    };

    use super::{
        ApplicationGrouping, ApplicationKey, ApplicationResource, ApplicationWorkloadKind,
        Coverage, MemberSelection, ResourceListError, label, matching_members,
    };

    #[test]
    fn distinguishes_complete_partial_and_unavailable_lists() {
        let mut grouping = ApplicationGrouping {
            namespace: "team".into(),
            groups: vec![],
            ungrouped: vec![],
            deployments_error: None,
            services_error: None,
            stateful_sets_error: None,
            daemon_sets_error: None,
        };
        let coverage = Coverage::of(&grouping);
        assert_eq!(coverage, Coverage::Complete);
        assert_eq!(
            coverage.empty_message(false),
            Some("No application members in this namespace.")
        );
        grouping.deployments_error = Some(ResourceListError::Forbidden {
            resource: "deployments",
            scope: "in the selected namespace",
        });
        let coverage = Coverage::of(&grouping);
        assert_eq!(coverage, Coverage::Partial);
        assert_eq!(
            coverage.empty_message(false),
            Some("The available list returned no members.")
        );
        grouping.services_error = Some(ResourceListError::Connection);
        grouping.stateful_sets_error = Some(ResourceListError::Connection);
        grouping.daemon_sets_error = Some(ResourceListError::Connection);
        let coverage = Coverage::of(&grouping);
        assert_eq!(coverage, Coverage::Unavailable);
        assert_eq!(coverage.empty_message(false), None);
    }

    #[test]
    fn matches_label_values_or_member_names_and_keeps_typed_identity() {
        let group = ApplicationGroup {
            key: ApplicationKey::PartOf("TeamSuite".into()),
            members: vec![
                ApplicationResource::Deployment {
                    summary: DeploymentSummary {
                        name: "web".into(),
                        namespace: "team".into(),
                        desired_replicas: 2,
                        ready_replicas: 1,
                        available_replicas: 1,
                        ..Default::default()
                    },
                    uid: Some("deployment-uid".into()),
                },
                ApplicationResource::Service(ServiceSummary {
                    name: "web-service".into(),
                    namespace: "team".into(),
                    uid: Some("service-uid".into()),
                    service_type: "ClusterIP".into(),
                    cluster_ip: None,
                    external_name: None,
                    ports: vec![],
                    ..Default::default()
                }),
            ],
        };
        assert_eq!(
            label(&group.key),
            ("app.kubernetes.io/part-of", "TeamSuite")
        );
        assert_eq!(
            label(&ApplicationKey::Name("web".into())),
            ("app.kubernetes.io/name", "web")
        );
        assert_eq!(
            matching_members(&group.members, Some(label(&group.key).1), "teamsuite").count(),
            2
        );
        assert_eq!(
            matching_members(&group.members, Some(label(&group.key).1), "other").count(),
            0
        );
        assert!(matches!(
            matching_members(&group.members, Some(label(&group.key).1), "-service").next(),
            Some(ApplicationResource::Service(row))
                if row.namespace == "team" && row.uid.as_deref() == Some("service-uid")
        ));
    }

    #[test]
    fn workload_navigation_rechecks_kind_namespace_and_uid_in_the_active_grouping() {
        for kind in [
            ApplicationWorkloadKind::StatefulSet,
            ApplicationWorkloadKind::DaemonSet,
        ] {
            let member = |kind, namespace: &str, uid: Option<&str>| {
                ApplicationResource::Workload(ApplicationWorkload {
                    kind,
                    name: "web".into(),
                    namespace: namespace.into(),
                    uid: uid.map(str::to_owned),
                    ready: None,
                    desired: None,
                })
            };
            assert!(MemberSelection::from_member(&member(kind, "team", None)).is_none());
            let original = member(kind, "team", Some("old"));
            let selected = MemberSelection::from_member(&original).unwrap();
            let mut grouping = ApplicationGrouping {
                namespace: "team".into(),
                groups: vec![],
                ungrouped: vec![original],
                deployments_error: None,
                services_error: None,
                stateful_sets_error: None,
                daemon_sets_error: None,
            };
            assert!(selected.current_member(&grouping).is_some());
            for replacement in [
                member(kind, "team", Some("new")),
                member(kind, "other", Some("old")),
                member(
                    if kind == ApplicationWorkloadKind::StatefulSet {
                        ApplicationWorkloadKind::DaemonSet
                    } else {
                        ApplicationWorkloadKind::StatefulSet
                    },
                    "team",
                    Some("old"),
                ),
            ] {
                grouping.ungrouped[0] = replacement;
                assert!(selected.current_member(&grouping).is_none());
            }
        }
    }

    #[test]
    fn requires_a_valid_uid_and_rechecks_the_member_in_the_active_grouping() {
        let deployment = |uid: Option<&str>| ApplicationResource::Deployment {
            summary: DeploymentSummary {
                name: "web".into(),
                namespace: "team".into(),
                desired_replicas: 2,
                ready_replicas: 1,
                available_replicas: 1,
                ..Default::default()
            },
            uid: uid.map(str::to_owned),
        };
        let service = |uid: Option<&str>| {
            ApplicationResource::Service(ServiceSummary {
                name: "web".into(),
                namespace: "team".into(),
                uid: uid.map(str::to_owned),
                service_type: "ClusterIP".into(),
                cluster_ip: None,
                external_name: None,
                ports: vec![],
                ..Default::default()
            })
        };
        for uid in [
            None,
            Some(""),
            Some("invalid uid"),
            Some("control\n"),
            Some(&"a".repeat(1025)),
        ] {
            assert!(MemberSelection::from_member(&deployment(uid)).is_none());
            assert!(MemberSelection::from_member(&service(uid)).is_none());
        }

        let selected_deployment =
            MemberSelection::from_member(&deployment(Some("original"))).unwrap();
        let selected_service = MemberSelection::from_member(&service(Some("original"))).unwrap();
        let mut grouping = ApplicationGrouping {
            namespace: "team".into(),
            groups: vec![ApplicationGroup {
                key: ApplicationKey::Name("group".into()),
                members: vec![deployment(Some("original"))],
            }],
            ungrouped: vec![service(Some("original"))],
            deployments_error: None,
            services_error: None,
            stateful_sets_error: None,
            daemon_sets_error: None,
        };
        assert!(selected_deployment.current_member(&grouping).is_some());
        assert!(selected_service.current_member(&grouping).is_some());
        grouping.groups[0].members[0] = deployment(Some("replacement"));
        assert!(selected_deployment.current_member(&grouping).is_none());
        grouping.namespace = "other".into();
        assert!(selected_service.current_member(&grouping).is_none());
    }
}
