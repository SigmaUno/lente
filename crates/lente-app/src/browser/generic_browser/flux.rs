use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{DiscoveredResource, verbs},
    flux::{FluxCondition, FluxConditionStatus, FluxKind, FluxReference, FluxSummary},
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
};

use super::ReadAccess;

const PRIMARY_CONDITIONS: [&str; 3] = ["Ready", "Reconciling", "Stalled"];

pub(super) fn eligible(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> bool {
    let api = &resource.api;
    FluxKind::from_resource(resource).is_some()
        && api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
        && resource.read_verbs.contains(&verbs::GET)
        && object.namespace.as_deref() == Some(namespace)
        && object.uid.as_deref().is_some_and(valid_resource_uid)
}

pub(super) async fn load(
    access: ReadAccess,
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
) -> Result<FluxSummary, String> {
    let summary = access.describe_flux(resource, object).await?;
    if !matches_selection(&summary, resource, object) {
        return Err("The Flux status did not match the selected object.".into());
    }
    Ok(summary)
}

fn matches_selection(
    summary: &FluxSummary,
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
) -> bool {
    summary.selected == *object
        && summary.api_version == resource.api.api_version
        && FluxKind::from_resource(resource) == Some(summary.kind)
}

pub(super) fn render(summary: &FluxSummary) -> AnyElement {
    let primary = PRIMARY_CONDITIONS.map(|kind| {
        let condition = summary
            .conditions
            .iter()
            .find(|condition| condition.kind == kind);
        condition_row(kind, condition)
    });
    let additional = summary
        .conditions
        .iter()
        .filter(|condition| !PRIMARY_CONDITIONS.contains(&condition.kind))
        .map(|condition| condition_row(condition.kind, Some(condition)));
    let suspension = match summary.suspended {
        Some(true) => "Suspended",
        Some(false) => "Active",
        None => "Not declared",
    };
    let generation = summary
        .observed_generation
        .map_or_else(|| "Unreported".into(), |generation| generation.to_string());
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_2()
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(format!("Suspension · {suspension}"))
                .child(format!("Observed generation · {generation}")),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().font_semibold().child("Conditions"))
                .children(primary.into_iter().chain(additional)),
        )
        .when(!summary.kind.is_source(), |pane| {
            pane.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Declared source"))
                    .child(
                        summary.source.as_ref().map_or_else(
                            || "No source reference reported.".into(),
                            reference_label,
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Declared dependencies"))
                    .when(summary.dependencies_truncated, |section| {
                        section
                            .child("Additional dependency references omitted by the summary limit.")
                    })
                    .when(summary.dependencies.is_empty(), |section| {
                        section.child("No dependency references shown.")
                    })
                    .children(
                        summary
                            .dependencies
                            .iter()
                            .map(|reference| div().child(reference_label(reference))),
                    ),
            )
        })
        .into_any_element()
}

fn condition_row(kind: &str, condition: Option<&FluxCondition>) -> Div {
    let status = status_label(condition.map(|condition| condition.status));
    div()
        .flex()
        .flex_wrap()
        .gap_3()
        .child(format!("{kind} · {status}"))
        .when_some(
            condition.and_then(|condition| condition.observed_generation),
            |row, generation| row.child(format!("Observed generation · {generation}")),
        )
        .when_some(
            condition.and_then(|condition| condition.last_transition_time),
            |row, time| row.child(format!("Last transition · {time}")),
        )
}

fn status_label(status: Option<FluxConditionStatus>) -> &'static str {
    match status {
        Some(FluxConditionStatus::True) => "True",
        Some(FluxConditionStatus::False) => "False",
        Some(FluxConditionStatus::Unknown) => "Unknown",
        Some(FluxConditionStatus::Unreported) | None => "Unreported",
    }
}

fn reference_label(reference: &FluxReference) -> String {
    match &reference.namespace {
        Some(namespace) => format!("{} · {namespace}/{}", reference.kind, reference.name),
        None => format!(
            "{} · {} (namespace not specified)",
            reference.kind, reference.name
        ),
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::discovery::{ApiResource, Scope};

    use super::{
        DiscoveredResource, FluxConditionStatus, FluxKind, FluxReference, FluxSummary,
        GenericObjectSummary, eligible, matches_selection, reference_label, status_label, verbs,
    };

    #[test]
    fn requires_the_active_selection_and_discovered_flux_version() {
        let resource = DiscoveredResource {
            api: ApiResource {
                group: "helm.toolkit.fluxcd.io".into(),
                version: "v2beta2".into(),
                api_version: "helm.toolkit.fluxcd.io/v2beta2".into(),
                plural: "helmreleases".into(),
                kind: "HelmRelease".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("uid-web".into()),
        };
        let mut summary = FluxSummary {
            selected: object.clone(),
            api_version: resource.api.api_version.clone(),
            kind: FluxKind::HelmRelease,
            suspended: None,
            observed_generation: None,
            conditions: Vec::new(),
            source: None,
            dependencies: Vec::new(),
            dependencies_truncated: false,
        };
        assert!(eligible(&resource, &object, "team"));
        assert!(matches_selection(&summary, &resource, &object));
        assert!(!eligible(&resource, &object, "other"));
        let mut list_only = resource.clone();
        list_only.read_verbs = vec![verbs::LIST];
        assert!(!eligible(&list_only, &object, "team"));
        let mut source = resource.clone();
        source.api.group = "source.toolkit.fluxcd.io".into();
        source.api.version = "v1beta2".into();
        source.api.api_version = "source.toolkit.fluxcd.io/v1beta2".into();
        source.api.kind = "HelmChart".into();
        source.api.plural = "helmcharts".into();
        assert!(eligible(&source, &object, "team"));
        source.scope = Scope::Cluster;
        assert!(!eligible(&source, &object, "team"));

        summary.api_version = "helm.toolkit.fluxcd.io/v2".into();
        assert!(!matches_selection(&summary, &resource, &object));
        summary.api_version.clone_from(&resource.api.api_version);
        object.uid = Some("replacement".into());
        assert!(!matches_selection(&summary, &resource, &object));
        object.uid = None;
        assert!(!eligible(&resource, &object, "team"));
    }

    #[test]
    fn labels_unknown_status_and_declared_reference_namespaces() {
        assert_eq!(status_label(Some(FluxConditionStatus::Unknown)), "Unknown");
        assert_eq!(
            status_label(Some(FluxConditionStatus::Unreported)),
            "Unreported"
        );
        assert_eq!(status_label(None), "Unreported");
        let mut reference = FluxReference {
            kind: "GitRepository",
            name: "apps".into(),
            namespace: None,
        };
        assert_eq!(
            reference_label(&reference),
            "GitRepository · apps (namespace not specified)"
        );
        reference.namespace = Some("flux-system".into());
        assert_eq!(
            reference_label(&reference),
            "GitRepository · flux-system/apps"
        );
    }
}
