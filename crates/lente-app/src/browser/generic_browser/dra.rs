use std::fmt::Display;

use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{DiscoveredResource, Scope, verbs},
    dra::{
        DeviceRequest, DeviceTarget, DraDetails, DraSummary, ResourceClaimSummary,
        ResourceSliceSummary, SliceNodeSelector, supports_dra_summary,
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
    supports_dra_summary(resource)
        && resource.read_verbs.contains(&verbs::GET)
        && object.uid.as_deref().is_some_and(valid_resource_uid)
        && match resource.scope {
            Scope::Namespaced => object.namespace.as_deref() == Some(namespace),
            Scope::Cluster => object.namespace.is_none(),
        }
}

pub(super) fn matches_selection(
    summary: &DraSummary,
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
) -> bool {
    summary.object == *object
        && summary.api_version == resource.api.api_version
        && summary.details.kind() == resource.api.kind
}

pub(super) fn render(summary: &DraSummary) -> AnyElement {
    match &summary.details {
        DraDetails::ResourceClaim(claim) => render_claim(claim),
        DraDetails::ResourceClaimTemplate(requests) => requests_section(requests.as_deref()).p_2(),
        DraDetails::ResourceSlice(None) => div().p_2().child("ResourceSlice spec is absent."),
        DraDetails::ResourceSlice(Some(slice)) => render_slice(slice),
        DraDetails::DeviceClass(None) => div().p_2().child("DeviceClass spec is absent."),
        DraDetails::DeviceClass(Some(class)) => div()
            .flex()
            .flex_col()
            .gap_3()
            .p_2()
            .child(format!(
                "Extended resource name · {}",
                reported(class.extended_resource_name.as_deref())
            ))
            .child(format!("Selectors · {}", reported(class.selector_count)))
            .child(section(
                "Opaque configuration drivers",
                reported_list(
                    class.opaque_drivers.as_deref(),
                    "Driver configuration is absent.",
                    "No opaque configuration drivers.",
                    |driver| div().child(driver.clone()),
                ),
            )),
    }
    .into_any_element()
}

fn render_slice(slice: &ResourceSliceSummary) -> Div {
    let pool = slice.pool.as_ref();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .child(format!("Driver · {}", reported(slice.driver.as_deref())))
        .child(format!(
            "Pool · {}",
            reported(pool.and_then(|pool| pool.name.as_deref()))
        ))
        .child(format!(
            "Pool generation · {}",
            reported(pool.and_then(|pool| pool.generation))
        ))
        .child(format!(
            "Slices in pool · {}",
            reported(pool.and_then(|pool| pool.resource_slice_count))
        ))
        .child(selector_label(slice.node_selector.as_ref()))
        .child(format!(
            "Devices in this slice · {}",
            reported(slice.device_count)
        ))
}

fn selector_label(selector: Option<&SliceNodeSelector>) -> String {
    match selector {
        None => "Slice node selector · Absent".into(),
        Some(selector) => format!(
            "Slice node selector · Present · Terms {}",
            reported(selector.term_count)
        ),
    }
}

fn requests_section(requests: Option<&[DeviceRequest]>) -> Div {
    section(
        "Device requests",
        reported_list(
            requests,
            "Device requests are absent.",
            "No device requests.",
            render_request,
        ),
    )
}

fn render_claim(claim: &ResourceClaimSummary) -> Div {
    let pane = div()
        .flex()
        .flex_col()
        .gap_3()
        .p_2()
        .child(requests_section(claim.requests.as_deref()));
    let Some(status) = &claim.status else {
        return pane.child("Claim status has not been reported.");
    };
    let allocation = status.allocation.as_ref().map_or_else(
        || div().child("No allocation reported."),
        |allocation| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(format!(
                    "Allocated at · {}",
                    reported(allocation.allocated_at)
                ))
                .child(reported_list(
                    allocation.devices.as_deref(),
                    "Allocated devices have not been reported.",
                    "No allocated devices.",
                    |device| {
                        div().child(format!(
                            "{} · Request {} · Driver {} · Pool {}",
                            device.device, device.request, device.driver, device.pool
                        ))
                    },
                ))
        },
    );
    pane.child(section("Allocation", allocation)).child(section(
        "Reservations",
        reported_list(
            status.reserved_for.as_deref(),
            "Reservations have not been reported.",
            "No reservations.",
            |consumer| {
                let group = match consumer.api_group.as_deref() {
                    Some("") => "core",
                    Some(group) => group,
                    None => "Unreported",
                };
                div().child(format!(
                    "{} · {} · Group {group} · UID {}",
                    consumer.name, consumer.resource, consumer.uid
                ))
            },
        ),
    ))
}

fn render_request(request: &DeviceRequest) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_semibold().child(request.name.clone()))
        .when_some(request.exactly.as_ref(), |row, target| {
            row.child(target_label(target))
        })
        .when(
            request.exactly.is_none() || request.first_available.is_some(),
            |row| {
                row.child(
                    section(
                        "Prioritized alternatives",
                        reported_list(
                            request.first_available.as_deref(),
                            "Alternatives are absent.",
                            "No alternatives.",
                            |alternative| {
                                div().child(format!(
                                    "{} · {}",
                                    alternative.name,
                                    target_label(&alternative.target)
                                ))
                            },
                        ),
                    )
                    .pl_3(),
                )
            },
        )
}

fn section(title: &'static str, body: Div) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_semibold().child(title))
        .child(body)
}

fn target_label(target: &DeviceTarget) -> String {
    format!(
        "Class {} · Mode {} · Count {}",
        target.device_class_name,
        reported(target.allocation_mode.as_deref()),
        reported(target.count),
    )
}

fn reported(value: Option<impl Display>) -> String {
    value.map_or_else(|| "Unreported".into(), |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        dra::{DeviceTarget, DraDetails, DraSummary, ResourceClaimSummary, SliceNodeSelector},
        generic_resources::GenericObjectSummary,
    };

    use super::{eligible, matches_selection, reported, selector_label, target_label};

    #[test]
    fn template_and_slice_use_their_discovered_scope_and_show_missing_selector_terms() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "resource.k8s.io".into(),
                version: "v1beta2".into(),
                api_version: "resource.k8s.io/v1beta2".into(),
                kind: "ResourceClaimTemplate".into(),
                plural: "resourceclaimtemplates".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "example".into(),
            namespace: Some("team".into()),
            uid: Some("selected-uid".into()),
        };
        assert!(eligible(&resource, &object, "team"));
        assert!(!eligible(&resource, &object, "other"));
        resource.api.kind = "ResourceSlice".into();
        resource.api.plural = "resourceslices".into();
        assert!(!eligible(&resource, &object, "team"));
        resource.scope = Scope::Cluster;
        assert!(!eligible(&resource, &object, "team"));
        object.namespace = None;
        assert!(eligible(&resource, &object, "team"));
        let mut summary = DraSummary {
            object: object.clone(),
            api_version: resource.api.api_version.clone(),
            details: DraDetails::ResourceSlice(None),
        };
        assert!(matches_selection(&summary, &resource, &object));
        summary.details = DraDetails::ResourceClaimTemplate(None);
        assert!(!matches_selection(&summary, &resource, &object));
        assert_eq!(selector_label(None), "Slice node selector · Absent");
        assert_eq!(
            selector_label(Some(&SliceNodeSelector { term_count: None })),
            "Slice node selector · Present · Terms Unreported"
        );
        assert_eq!(
            selector_label(Some(&SliceNodeSelector {
                term_count: Some(0)
            })),
            "Slice node selector · Present · Terms 0"
        );
    }

    #[test]
    fn enables_summaries_for_the_selected_served_version_and_scope() {
        let resource = |kind: &str, plural: &str, scope| DiscoveredResource {
            api: ApiResource {
                group: "resource.k8s.io".into(),
                version: "v1beta2".into(),
                api_version: "resource.k8s.io/v1beta2".into(),
                kind: kind.into(),
                plural: plural.into(),
            },
            scope,
            read_verbs: vec![verbs::GET],
        };
        let claim = resource("ResourceClaim", "resourceclaims", Scope::Namespaced);
        let class = resource("DeviceClass", "deviceclasses", Scope::Cluster);
        let object = GenericObjectSummary {
            name: "gpu".into(),
            namespace: Some("team".into()),
            uid: Some("claim-uid".into()),
        };
        let class_object = GenericObjectSummary {
            namespace: None,
            uid: Some("class-uid".into()),
            ..object.clone()
        };
        assert!(eligible(&claim, &object, "team"));
        assert!(!eligible(&claim, &object, "other"));
        assert!(!eligible(&claim, &class_object, "team"));
        assert!(eligible(&class, &class_object, "team"));
        assert!(eligible(&class, &class_object, "other"));
        assert!(!eligible(&class, &object, "team"));

        let summary = DraSummary {
            object: object.clone(),
            api_version: claim.api.api_version.clone(),
            details: DraDetails::ResourceClaim(ResourceClaimSummary {
                requests: Some(Vec::new()),
                status: None,
            }),
        };
        assert!(matches_selection(&summary, &claim, &object));
        assert!(!matches_selection(&summary, &class, &object));
        let mut replaced = object.clone();
        replaced.uid = Some("new-uid".into());
        assert!(!matches_selection(&summary, &claim, &replaced));
        let mut other_version = claim.clone();
        other_version.api.api_version = "resource.k8s.io/v1".into();
        other_version.api.version = "v1".into();
        assert!(!matches_selection(&summary, &other_version, &object));
        other_version.read_verbs.clear();
        assert!(!eligible(&other_version, &object, "team"));
    }

    #[test]
    fn displays_missing_values_without_inventing_a_mode_or_count() {
        let target = DeviceTarget {
            device_class_name: "gpu".into(),
            allocation_mode: Some("All".into()),
            count: None,
        };
        assert_eq!(
            target_label(&target),
            "Class gpu · Mode All · Count Unreported"
        );
        assert_eq!(reported(None::<usize>), "Unreported");
        assert_eq!(reported(Some(0)), "0");
    }
}
