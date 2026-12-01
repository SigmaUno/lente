use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{DiscoveredResource, Scope, verbs},
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
    trivy_report::{
        ReportOwner, ReportScanner, SeverityCounts, TrivyReportKind, TrivyReportSummary,
    },
};

pub(super) fn eligible(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> bool {
    TrivyReportKind::from_resource(resource).is_some()
        && resource.read_verbs.contains(&verbs::GET)
        && object.namespace.as_deref()
            == match resource.scope {
                Scope::Namespaced => Some(namespace),
                Scope::Cluster => None,
            }
        && object.uid.as_deref().is_some_and(valid_resource_uid)
}

pub(in crate::browser) fn render(summary: &TrivyReportSummary) -> AnyElement {
    let audit = summary.kind != TrivyReportKind::Vulnerability;
    let (time_label, time) = if summary.kind.is_infrastructure() {
        ("Report created", summary.created_at)
    } else {
        ("Report updated", summary.updated_at)
    };
    let time = time.map_or_else(|| "Unreported".into(), |time| time.to_string());
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .child(format!("{time_label} · {time}"))
        .child(format!("Scanner · {}", scanner_label(summary.scanner)))
        .child(format!(
            "{} · {}",
            if audit {
                "Audited resource"
            } else {
                "Workload owner"
            },
            owner_label(summary.owner.as_ref())
        ))
        .child(div().font_semibold().child(if audit {
            "Failed checks by severity"
        } else {
            "Vulnerabilities by severity"
        }))
        .children(
            severity_rows(summary.counts.as_ref())
                .into_iter()
                .take(if audit { 4 } else { 6 })
                .map(|(severity, count)| div().child(format!("{severity} · {count}"))),
        )
        .into_any_element()
}

fn severity_rows(counts: Option<&SeverityCounts>) -> [(&'static str, String); 6] {
    [
        ("Critical", counts.and_then(|counts| counts.critical_count)),
        ("High", counts.and_then(|counts| counts.high_count)),
        ("Medium", counts.and_then(|counts| counts.medium_count)),
        ("Low", counts.and_then(|counts| counts.low_count)),
        (
            "Unknown severity",
            counts.and_then(|counts| counts.unknown_count),
        ),
        ("None", counts.and_then(|counts| counts.none_count)),
    ]
    .map(|(severity, count)| {
        (
            severity,
            count.map_or_else(|| "Unreported".into(), |count| count.to_string()),
        )
    })
}

fn scanner_label(scanner: Option<ReportScanner>) -> &'static str {
    match scanner {
        Some(ReportScanner::Trivy) => "Trivy",
        Some(ReportScanner::TrivyOperator) => "Trivy Operator",
        Some(ReportScanner::Unknown) => "Unknown",
        None => "Unreported",
    }
}

fn owner_label(owner: Option<&ReportOwner>) -> String {
    match owner {
        Some(ReportOwner::Workload { kind, name } | ReportOwner::Resource { kind, name }) => {
            format!("{kind}/{name}")
        }
        Some(ReportOwner::Unknown) => "Unknown".into(),
        None => "Unreported".into(),
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        generic_resources::GenericObjectSummary,
        trivy_report::{ReportOwner, ReportScanner, SeverityCounts},
    };

    use super::{eligible, owner_label, scanner_label, severity_rows};

    #[test]
    fn summary_is_available_for_an_exact_get_enabled_namespaced_report() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "aquasecurity.github.io".into(),
                version: "v1alpha2".into(),
                api_version: "aquasecurity.github.io/v1alpha2".into(),
                plural: "vulnerabilityreports".into(),
                kind: "VulnerabilityReport".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET, verbs::LIST],
        };
        let mut selected = GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("fixture-uid".into()),
        };
        assert!(eligible(&resource, &selected, "team"));
        assert!(!eligible(&resource, &selected, "other"));
        selected.uid = None;
        assert!(!eligible(&resource, &selected, "team"));
        selected.uid = Some("fixture-uid".into());
        resource.api.kind = "ConfigAuditReport".into();
        resource.api.plural = "configauditreports".into();
        assert!(eligible(&resource, &selected, "team"));
        resource.scope = Scope::Cluster;
        assert!(!eligible(&resource, &selected, "team"));
        resource.api.kind = "ClusterInfraAssessmentReport".into();
        resource.api.plural = "clusterinfraassessmentreports".into();
        assert!(!eligible(&resource, &selected, "team"));
        selected.namespace = None;
        assert!(eligible(&resource, &selected, "team"));
        resource.api.kind = "InfraAssessmentReport".into();
        resource.api.plural = "infraassessmentreports".into();
        assert!(!eligible(&resource, &selected, "team"));
        selected.namespace = Some("team".into());
        resource.scope = Scope::Namespaced;
        assert!(eligible(&resource, &selected, "team"));
        resource.read_verbs = vec![verbs::LIST];
        assert!(!eligible(&resource, &selected, "team"));
    }

    #[test]
    fn severity_and_attribution_labels_preserve_unreported_data() {
        let counts = SeverityCounts {
            critical_count: Some(0),
            high_count: Some(12),
            medium_count: None,
            low_count: Some(4),
            unknown_count: Some(1),
            none_count: None,
        };
        assert_eq!(
            severity_rows(Some(&counts)).map(|(_, count)| count),
            ["0", "12", "Unreported", "4", "1", "Unreported"]
        );
        assert!(
            severity_rows(None)
                .iter()
                .all(|(_, count)| count == "Unreported")
        );
        assert_eq!(scanner_label(Some(ReportScanner::Trivy)), "Trivy");
        assert_eq!(scanner_label(Some(ReportScanner::Unknown)), "Unknown");
        assert_eq!(scanner_label(None), "Unreported");
        assert_eq!(
            owner_label(Some(&ReportOwner::Workload {
                kind: "ReplicaSet",
                name: "web".into(),
            })),
            "ReplicaSet/web"
        );
        assert_eq!(owner_label(Some(&ReportOwner::Unknown)), "Unknown");
        assert_eq!(owner_label(None), "Unreported");
    }
}
