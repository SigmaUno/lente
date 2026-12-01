use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{DiscoveredResource, Scope, verbs},
    gateway_api::{
        ConditionStatus, GatewayApiDetails, GatewayApiSummary, GatewayCondition, GrantTarget,
        ParentReference, supports_gateway_summary,
    },
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
};

use super::reported_list;

pub(super) fn eligible(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> bool {
    supports_gateway_summary(resource)
        && resource.read_verbs.contains(&verbs::GET)
        && object.uid.as_deref().is_some_and(valid_resource_uid)
        && match resource.scope {
            Scope::Cluster => object.namespace.is_none(),
            Scope::Namespaced => object.namespace.as_deref() == Some(namespace),
        }
}

pub(super) fn matches_selection(
    summary: &GatewayApiSummary,
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
) -> bool {
    summary.object == *object
        && summary.api_version == resource.api.api_version
        && summary.details.kind() == resource.api.kind
}

pub(super) fn render(summary: &GatewayApiSummary) -> AnyElement {
    let body = div().flex().flex_col().gap_3();
    match &summary.details {
        GatewayApiDetails::Gateway(None) => body.child("Gateway status has not been reported."),
        GatewayApiDetails::Gateway(Some(status)) => {
            body.child(conditions(status.conditions.as_deref())).child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Listener statuses"))
                    .child(reported_list(
                        status.listeners.as_deref(),
                        "Listener status has not been reported.",
                        "No listener statuses.",
                        |listener| {
                            let attached = listener
                                .attached_routes
                                .map_or_else(|| "Unreported".into(), |count| count.to_string());
                            let supported = match listener.supported_kinds.as_deref() {
                                None => "Unreported".into(),
                                Some([]) => "None".into(),
                                Some(kinds) => kinds
                                    .iter()
                                    .map(|kind| {
                                        format!(
                                            "{} ({})",
                                            kind.kind,
                                            group_label(kind.group.as_deref())
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            };
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .pl_3()
                                .child(div().font_semibold().child(listener.name.clone()))
                                .child(format!("Attached routes · {attached}"))
                                .child(format!("Supported route kinds · {supported}"))
                                .child(conditions(listener.conditions.as_deref()))
                        },
                    )),
            )
        }
        GatewayApiDetails::HttpRoute(route)
        | GatewayApiDetails::GrpcRoute(route)
        | GatewayApiDetails::TcpRoute(route)
        | GatewayApiDetails::TlsRoute(route)
        | GatewayApiDetails::UdpRoute(route) => body
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Declared parent references"))
                    .child(reported_list(
                        route.parent_refs.as_deref(),
                        "Parent references are absent.",
                        "No declared parent references.",
                        |reference| div().child(reference_label(reference)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Controller reports"))
                    .child(reported_list(
                        route.parents.as_deref(),
                        "Parent status has not been reported.",
                        "No controller reports.",
                        |parent| {
                            controller_report(
                                &parent.controller_name,
                                &parent.parent_ref,
                                parent.conditions.as_deref(),
                            )
                        },
                    )),
            ),
        GatewayApiDetails::GatewayClass(class) => body
            .child(format!(
                "Controller · {}",
                class.controller_name.as_deref().unwrap_or("Unreported")
            ))
            .child(class.accepted.as_ref().map_or_else(
                || "Acceptance has not been reported.".into(),
                condition_label,
            )),
        GatewayApiDetails::ReferenceGrant(grant) => body
            .child(div().font_semibold().child("Sources"))
            .child(reported_list(
                grant.from.as_deref(),
                "Grant sources are absent.",
                "No grant sources.",
                |source| {
                    div().child(format!(
                        "Kind {} · Group {} · Namespace {}",
                        source.kind,
                        group_label(Some(&source.group)),
                        source.namespace
                    ))
                },
            ))
            .child(div().font_semibold().child("Targets"))
            .child(reported_list(
                grant.to.as_deref(),
                "Grant targets are absent.",
                "No grant targets.",
                |target| {
                    div().child(grant_target_label(
                        target,
                        summary.object.namespace.as_deref(),
                    ))
                },
            )),
        GatewayApiDetails::BackendTlsPolicy(policy) => body
            .child(div().font_semibold().child("Target references"))
            .child(reported_list(
                policy.target_refs.as_deref(),
                "Policy target references are absent.",
                "No policy target references.",
                |target| div().child(reference_label(target)),
            ))
            .child(div().font_semibold().child("Ancestor reports"))
            .child(reported_list(
                policy.ancestors.as_deref(),
                "Ancestor status has not been reported.",
                "No ancestor reports.",
                |ancestor| {
                    controller_report(
                        &ancestor.controller_name,
                        &ancestor.ancestor_ref,
                        ancestor.conditions.as_deref(),
                    )
                },
            )),
    }
    .into_any_element()
}

fn controller_report(
    controller: &str,
    reference: &ParentReference,
    reports: Option<&[GatewayCondition]>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .pl_3()
        .child(
            div()
                .font_semibold()
                .child(format!("Controller · {controller}")),
        )
        .child(reference_label(reference))
        .child(conditions(reports))
}

fn grant_target_label(target: &GrantTarget, namespace: Option<&str>) -> String {
    format!(
        "Kind {} · Group {} · Namespace {} · Name {}",
        target.kind,
        group_label(Some(&target.group)),
        namespace.unwrap_or("Unspecified"),
        target.name.as_deref().unwrap_or("All names"),
    )
}

fn conditions(items: Option<&[GatewayCondition]>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_semibold().child("Conditions"))
        .child(reported_list(
            items,
            "Conditions have not been reported.",
            "No conditions.",
            |condition| div().child(condition_label(condition)),
        ))
}

fn reference_label(reference: &ParentReference) -> String {
    let mut label = format!(
        "{} · Kind {} · Group {} · Namespace {}",
        reference.name,
        reference.kind.as_deref().unwrap_or("Unspecified"),
        group_label(reference.group.as_deref()),
        reference.namespace.as_deref().unwrap_or("Unspecified"),
    );
    if let Some(section) = &reference.section_name {
        label.push_str(&format!(" · Section {section}"));
    }
    if let Some(port) = reference.port {
        label.push_str(&format!(" · Port {port}"));
    }
    label
}

fn group_label(group: Option<&str>) -> &str {
    match group {
        None => "Unspecified",
        Some("") => "core",
        Some(group) => group,
    }
}

fn condition_label(condition: &GatewayCondition) -> String {
    let status = match condition.status {
        ConditionStatus::True => "True",
        ConditionStatus::False => "False",
        ConditionStatus::Unknown => "Unknown",
    };
    let mut label = format!("{} · {status}", condition.condition_type);
    if let Some(reason) = &condition.reason {
        label.push_str(&format!(" · {reason}"));
    }
    if let Some(generation) = condition.observed_generation {
        label.push_str(&format!(" · Observed generation {generation}"));
    }
    label
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        gateway_api::{
            ConditionStatus, GatewayApiDetails, GatewayApiSummary, GatewayClassSummary,
            GatewayCondition, GrantTarget, HttpRouteSummary, ParentReference,
        },
        generic_resources::GenericObjectSummary,
    };

    use super::{
        condition_label, eligible, grant_target_label, matches_selection, reference_label,
    };

    #[test]
    fn gateway_class_and_namespaced_policy_kinds_use_their_discovered_scope() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "gateway.networking.k8s.io".into(),
                version: "v1beta1".into(),
                api_version: "gateway.networking.k8s.io/v1beta1".into(),
                kind: "GatewayClass".into(),
                plural: "gatewayclasses".into(),
            },
            scope: Scope::Cluster,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "edge".into(),
            namespace: None,
            uid: Some("current".into()),
        };
        let summary = GatewayApiSummary {
            object: object.clone(),
            api_version: resource.api.api_version.clone(),
            details: GatewayApiDetails::GatewayClass(GatewayClassSummary {
                controller_name: None,
                accepted: None,
            }),
        };
        assert!(eligible(&resource, &object, "team"));
        assert!(matches_selection(&summary, &resource, &object));
        object.namespace = Some("team".into());
        assert!(!eligible(&resource, &object, "team"));
        assert!(!matches_selection(&summary, &resource, &object));

        for (kind, plural) in [
            ("ReferenceGrant", "referencegrants"),
            ("BackendTLSPolicy", "backendtlspolicies"),
        ] {
            resource.scope = Scope::Cluster;
            resource.api.kind = kind.into();
            resource.api.plural = plural.into();
            assert!(!eligible(&resource, &object, "team"));
            resource.scope = Scope::Namespaced;
            assert!(eligible(&resource, &object, "team"));
            assert!(!eligible(&resource, &object, "other"));
        }
    }

    #[test]
    fn grant_targets_use_the_grants_namespace_and_show_wildcard_names() {
        let target = GrantTarget {
            group: String::new(),
            kind: "Service".into(),
            name: None,
        };
        assert_eq!(
            grant_target_label(&target, Some("team")),
            "Kind Service · Group core · Namespace team · Name All names"
        );
    }

    #[test]
    fn summary_requires_the_selected_served_kind_and_object_identity() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "gateway.networking.k8s.io".into(),
                version: "v1beta1".into(),
                api_version: "gateway.networking.k8s.io/v1beta1".into(),
                kind: "HTTPRoute".into(),
                plural: "httproutes".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "edge".into(),
            namespace: Some("team".into()),
            uid: Some("current".into()),
        };
        let summary = GatewayApiSummary {
            object: object.clone(),
            api_version: resource.api.api_version.clone(),
            details: GatewayApiDetails::HttpRoute(HttpRouteSummary {
                parent_refs: None,
                parents: None,
            }),
        };

        assert!(eligible(&resource, &object, "team"));
        assert!(!eligible(&resource, &object, "other"));
        assert!(matches_selection(&summary, &resource, &object));
        resource.api.api_version = "gateway.networking.k8s.io/v1".into();
        resource.api.version = "v1".into();
        assert!(eligible(&resource, &object, "team"));
        assert!(!matches_selection(&summary, &resource, &object));
        resource.api.api_version.clone_from(&summary.api_version);
        resource.api.version = "v1beta1".into();
        object.uid = Some("replaced".into());
        assert!(!matches_selection(&summary, &resource, &object));
        object.uid = None;
        assert!(!eligible(&resource, &object, "team"));
        object.uid = Some("current".into());
        resource.api.plural = "gateways".into();
        assert!(!eligible(&resource, &object, "team"));
    }

    #[test]
    fn labels_preserve_unknown_conditions_and_unspecified_reference_fields() {
        let condition = GatewayCondition {
            condition_type: "ResolvedRefs".into(),
            status: ConditionStatus::Unknown,
            reason: Some("Pending".into()),
            observed_generation: Some(4),
        };
        assert_eq!(
            condition_label(&condition),
            "ResolvedRefs · Unknown · Pending · Observed generation 4"
        );
        let mut reference = ParentReference {
            group: None,
            kind: None,
            namespace: None,
            name: "unreported".into(),
            section_name: None,
            port: None,
        };
        assert_eq!(
            reference_label(&reference),
            "unreported · Kind Unspecified · Group Unspecified · Namespace Unspecified"
        );
        reference.group = Some(String::new());
        reference.kind = Some("Service".into());
        reference.namespace = Some("other".into());
        reference.section_name = Some("http".into());
        reference.port = Some(8080);
        assert_eq!(
            reference_label(&reference),
            "unreported · Kind Service · Group core · Namespace other · Section http · Port 8080"
        );
    }
}
