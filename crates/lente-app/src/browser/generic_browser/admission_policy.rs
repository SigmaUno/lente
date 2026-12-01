use std::fmt::Display;

use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    admission_policy::{
        AdmissionPolicyDetails, AdmissionPolicySummary, FailurePolicy, MatchRuleCounts,
        PolicyStatus, ReinvocationPolicy, ValidationAction, supports_admission_summary,
    },
    discovery::{DiscoveredResource, verbs},
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
};

pub(super) fn eligible(resource: &DiscoveredResource, object: &GenericObjectSummary) -> bool {
    supports_admission_summary(resource)
        && resource.read_verbs.contains(&verbs::GET)
        && object.namespace.is_none()
        && object.uid.as_deref().is_some_and(valid_resource_uid)
}

pub(super) fn matches_selection(
    summary: &AdmissionPolicySummary,
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
) -> bool {
    summary.object == *object
        && summary.api_version == resource.api.api_version
        && summary.details.kind() == resource.api.kind
}

pub(super) fn render(summary: &AdmissionPolicySummary) -> AnyElement {
    let pane = div().flex().flex_col().gap_3().p_2();
    match &summary.details {
        AdmissionPolicyDetails::Policy(policy) => pane
            .child(failure_label(policy.failure_policy))
            .child(rule_counts(&policy.match_rules))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Validations", policy.validation_count))
                    .child(field("Match conditions", policy.match_condition_count))
                    .child(field("Audit annotations", policy.audit_annotation_count))
                    .child(field("Variables", policy.variable_count)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_semibold().child("Policy status"))
                    .children(
                        status_lines(policy.status.as_ref())
                            .into_iter()
                            .map(|line| div().child(line)),
                    ),
            ),
        AdmissionPolicyDetails::Binding(binding) => pane
            .child(field("Target policy", binding.policy_name.as_deref()))
            .child(format!(
                "Validation actions · {}",
                actions_label(binding.validation_actions.as_deref())
            ))
            .child(rule_counts(&binding.match_rules)),
        AdmissionPolicyDetails::MutatingPolicy(policy) => pane
            .child(failure_label(policy.failure_policy))
            .child(reinvocation_label(policy.reinvocation_policy))
            .child(rule_counts(&policy.match_rules))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Mutations", policy.mutation_count))
                    .child(field("Match conditions", policy.match_condition_count))
                    .child(field("Variables", policy.variable_count)),
            ),
        AdmissionPolicyDetails::MutatingBinding(binding) => pane
            .child(field("Target policy", binding.policy_name.as_deref()))
            .child(rule_counts(&binding.match_rules)),
    }
    .into_any_element()
}

fn failure_label(policy: Option<FailurePolicy>) -> String {
    let label = policy.map(|policy| match policy {
        FailurePolicy::Fail => "Fail",
        FailurePolicy::Ignore => "Ignore",
        FailurePolicy::Unknown => "Unknown",
    });
    field("Failure policy", label)
}

fn reinvocation_label(policy: Option<ReinvocationPolicy>) -> String {
    let label = policy.map(|policy| match policy {
        ReinvocationPolicy::Never => "Never",
        ReinvocationPolicy::IfNeeded => "If needed",
        ReinvocationPolicy::Unknown => "Unknown",
    });
    field("Reinvocation policy", label)
}

fn rule_counts(rules: &MatchRuleCounts) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap_3()
        .child(field("Included resource rules", rules.included))
        .child(field("Excluded resource rules", rules.excluded))
}

fn status_lines(status: Option<&PolicyStatus>) -> Vec<String> {
    let Some(status) = status else {
        return vec!["Policy status has not been reported.".into()];
    };
    let mut lines = vec![
        field("Observed generation", status.observed_generation),
        field("Conditions", status.condition_count),
    ];
    if let Some(checking) = &status.type_checking {
        lines.push("Type checking · Reported".into());
        lines.push(field("Type-check warnings", checking.warning_count));
    } else {
        lines.push("Type checking · Unreported".into());
    }
    lines
}

fn actions_label(actions: Option<&[ValidationAction]>) -> String {
    match actions {
        None => "Unreported".into(),
        Some([]) => "None".into(),
        Some(actions) => actions
            .iter()
            .map(|action| match action {
                ValidationAction::Deny => "Deny",
                ValidationAction::Warn => "Warn",
                ValidationAction::Audit => "Audit",
                ValidationAction::Unknown => "Unknown",
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn field(label: &str, value: Option<impl Display>) -> String {
    match value {
        Some(value) => format!("{label} · {value}"),
        None => format!("{label} · Unreported"),
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        admission_policy::{
            AdmissionPolicyDetails, AdmissionPolicySummary, BindingSummary, MatchRuleCounts,
            MutatingBindingSummary, PolicyStatus, ReinvocationPolicy, TypeCheckingSummary,
            ValidationAction,
        },
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        generic_resources::GenericObjectSummary,
    };

    use super::{
        actions_label, eligible, field, matches_selection, reinvocation_label, status_lines,
    };

    #[test]
    fn selects_mutating_kinds_at_the_discovered_version_and_preserves_missing_fields() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "admissionregistration.k8s.io".into(),
                version: "v1alpha1".into(),
                api_version: "admissionregistration.k8s.io/v1alpha1".into(),
                kind: "MutatingAdmissionPolicyBinding".into(),
                plural: "mutatingadmissionpolicybindings".into(),
            },
            scope: Scope::Cluster,
            read_verbs: vec![verbs::GET],
        };
        let object = GenericObjectSummary {
            name: "example".into(),
            namespace: None,
            uid: Some("selected-uid".into()),
        };
        let summary = AdmissionPolicySummary {
            object: object.clone(),
            api_version: resource.api.api_version.clone(),
            details: AdmissionPolicyDetails::MutatingBinding(MutatingBindingSummary {
                policy_name: None,
                match_rules: MatchRuleCounts {
                    included: None,
                    excluded: Some(0),
                },
            }),
        };
        assert!(eligible(&resource, &object));
        assert!(matches_selection(&summary, &resource, &object));
        resource.api.kind = "MutatingAdmissionPolicy".into();
        assert!(!eligible(&resource, &object));
        resource.api.plural = "mutatingadmissionpolicies".into();
        assert!(eligible(&resource, &object));
        assert!(!matches_selection(&summary, &resource, &object));
        assert_eq!(reinvocation_label(None), "Reinvocation policy · Unreported");
        assert_eq!(
            reinvocation_label(Some(ReinvocationPolicy::IfNeeded)),
            "Reinvocation policy · If needed"
        );
        assert_eq!(field("Mutations", None::<usize>), "Mutations · Unreported");
        assert_eq!(field("Mutations", Some(0)), "Mutations · 0");
    }

    #[test]
    fn offers_only_get_enabled_cluster_scoped_policies_and_bindings() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "admissionregistration.k8s.io".into(),
                version: "v1beta1".into(),
                api_version: "admissionregistration.k8s.io/v1beta1".into(),
                kind: "ValidatingAdmissionPolicy".into(),
                plural: "validatingadmissionpolicies".into(),
            },
            scope: Scope::Cluster,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "example".into(),
            namespace: None,
            uid: Some("selected-uid".into()),
        };
        assert!(eligible(&resource, &object));
        object.namespace = Some("team".into());
        assert!(!eligible(&resource, &object));
        object.namespace = None;
        resource.scope = Scope::Namespaced;
        assert!(!eligible(&resource, &object));
        resource.scope = Scope::Cluster;
        resource.api.kind = "ValidatingAdmissionPolicyBinding".into();
        assert!(!eligible(&resource, &object));
        resource.api.plural = "validatingadmissionpolicybindings".into();
        assert!(eligible(&resource, &object));

        let summary = AdmissionPolicySummary {
            object: object.clone(),
            api_version: resource.api.api_version.clone(),
            details: AdmissionPolicyDetails::Binding(BindingSummary {
                policy_name: Some("target-policy".into()),
                validation_actions: Some(vec![ValidationAction::Deny]),
                match_rules: MatchRuleCounts {
                    included: None,
                    excluded: Some(0),
                },
            }),
        };
        assert!(matches_selection(&summary, &resource, &object));
        resource.api.api_version = "admissionregistration.k8s.io/v1".into();
        resource.api.version = "v1".into();
        assert!(!matches_selection(&summary, &resource, &object));
        resource.api.api_version.clone_from(&summary.api_version);
        resource.api.version = "v1beta1".into();
        object.uid = Some("replacement".into());
        assert!(!matches_selection(&summary, &resource, &object));
        resource.read_verbs.clear();
        assert!(!eligible(&resource, &object));
    }

    #[test]
    fn distinguishes_unreported_data_from_zero_and_empty_values() {
        assert_eq!(status_lines(None), ["Policy status has not been reported."]);
        let mut status = PolicyStatus {
            observed_generation: Some(4),
            condition_count: None,
            type_checking: None,
        };
        assert_eq!(
            status_lines(Some(&status)),
            [
                "Observed generation · 4",
                "Conditions · Unreported",
                "Type checking · Unreported"
            ]
        );
        status.condition_count = Some(0);
        status.type_checking = Some(TypeCheckingSummary {
            warning_count: Some(0),
        });
        assert_eq!(
            status_lines(Some(&status)),
            [
                "Observed generation · 4",
                "Conditions · 0",
                "Type checking · Reported",
                "Type-check warnings · 0"
            ]
        );
        assert_eq!(actions_label(None), "Unreported");
        assert_eq!(actions_label(Some(&[])), "None");
        assert_eq!(
            actions_label(Some(&[ValidationAction::Audit, ValidationAction::Unknown])),
            "Audit, Unknown"
        );
    }
}
