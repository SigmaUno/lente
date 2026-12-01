use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    argo_application::{ArgoApplicationCondition, ArgoApplicationDetails, ArgoKind, ArgoSummary},
    discovery::{DiscoveredResource, verbs},
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
};

pub(super) fn label(kind: ArgoKind) -> &'static str {
    match kind {
        ArgoKind::Application => "Argo CD status",
        ArgoKind::ApplicationSet => "ApplicationSet summary",
        ArgoKind::AppProject => "AppProject summary",
    }
}

pub(super) fn loading_label(kind: ArgoKind) -> &'static str {
    match kind {
        ArgoKind::Application => "Loading Argo CD status…",
        ArgoKind::ApplicationSet => "Loading ApplicationSet summary…",
        ArgoKind::AppProject => "Loading AppProject summary…",
    }
}

pub(super) fn render(summary: &ArgoSummary) -> AnyElement {
    match summary {
        ArgoSummary::Application(details) => render_application(details),
        ArgoSummary::ApplicationSet(details) => div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(format!(
                "Declared generators · {}",
                count(details.generator_count)
            ))
            .child(conditions(
                details
                    .conditions
                    .as_ref()
                    .map(|status| status.items.as_slice()),
                details
                    .conditions
                    .as_ref()
                    .is_some_and(|status| status.truncated),
            ))
            .into_any_element(),
        ArgoSummary::AppProject(details) => div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(format!(
                "Declared sources · {}",
                count(details.source_count)
            ))
            .child(format!(
                "Declared destinations · {}",
                count(details.destination_count)
            ))
            .child(format!("Declared roles · {}", count(details.role_count)))
            .into_any_element(),
    }
}

fn count(value: Option<usize>) -> String {
    value.map_or_else(|| "Unreported".into(), |count| count.to_string())
}

fn render_application(details: &ArgoApplicationDetails) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(format!(
                    "Health · {}",
                    status_label(details.health, details.health_reported)
                ))
                .child(format!(
                    "Sync · {}",
                    status_label(details.sync, details.sync_reported)
                )),
        )
        .child(conditions(
            Some(&details.conditions),
            details.conditions_truncated,
        ))
        .into_any_element()
}

fn conditions(items: Option<&[ArgoApplicationCondition]>, truncated: bool) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().font_semibold().child("Conditions"))
        .when(truncated, |pane| {
            pane.child("Additional conditions omitted by the summary limit.")
        })
        .when(items.is_none(), |pane| pane.child("Conditions unreported."))
        .when(
            items.is_some_and(<[ArgoApplicationCondition]>::is_empty),
            |pane| pane.child("No conditions reported."),
        )
        .children(items.unwrap_or_default().iter().map(|condition| {
            let time = condition.last_transition_time.map_or_else(
                || "Transition time unreported".into(),
                |time| time.to_string(),
            );
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(condition.kind)
                .child(time)
        }))
}

fn status_label(status: &'static str, reported: bool) -> &'static str {
    if reported { status } else { "Unreported" }
}

pub(super) fn kind(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> Option<ArgoKind> {
    let api = &resource.api;
    if !resource.read_verbs.contains(&verbs::GET)
        || api.api_version.split_once('/') != Some((api.group.as_str(), api.version.as_str()))
        || object.namespace.as_deref() != Some(namespace)
        || !object.uid.as_deref().is_some_and(valid_resource_uid)
    {
        return None;
    }
    ArgoKind::from_resource(resource)
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        generic_resources::GenericObjectSummary,
    };

    use super::{ArgoKind, count, kind, status_label};

    #[test]
    fn status_is_scoped_to_get_enabled_applications_and_distinguishes_missing_codes() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "argoproj.io".into(),
                version: "v1beta2".into(),
                api_version: "argoproj.io/v1beta2".into(),
                plural: "applications".into(),
                kind: "Application".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET, verbs::LIST],
        };
        let mut selected = GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("fixture-uid".into()),
        };
        assert_eq!(
            kind(&resource, &selected, "team"),
            Some(ArgoKind::Application)
        );
        assert!(kind(&resource, &selected, "other").is_none());
        let list_only = DiscoveredResource {
            read_verbs: vec![verbs::LIST],
            ..resource.clone()
        };
        assert!(kind(&list_only, &selected, "team").is_none());
        resource.api.kind = "ApplicationSet".into();
        resource.api.plural = "applicationsets".into();
        assert_eq!(
            kind(&resource, &selected, "team"),
            Some(ArgoKind::ApplicationSet)
        );
        resource.api.kind = "AppProject".into();
        resource.api.plural = "appprojects".into();
        assert_eq!(
            kind(&resource, &selected, "team"),
            Some(ArgoKind::AppProject)
        );
        selected.uid = None;
        assert!(kind(&resource, &selected, "team").is_none());

        assert_eq!(count(None), "Unreported");
        assert_eq!(count(Some(0)), "0");
        assert_eq!(status_label("Healthy", true), "Healthy");
        assert_eq!(status_label("Unknown", true), "Unknown");
        assert_eq!(status_label("Unknown", false), "Unreported");
    }
}
