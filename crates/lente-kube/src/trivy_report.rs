use k8s_openapi::{jiff::Timestamp, serde::Deserialize};
use kube::{Client, Config};
use serde_json::Value;
use thiserror::Error;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, dns_subdomain, valid_resource_uid},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrivyReportKind {
    Vulnerability,
    ConfigAudit,
    Infrastructure,
    ClusterInfrastructure,
}

impl TrivyReportKind {
    pub fn from_resource(resource: &DiscoveredResource) -> Option<Self> {
        let api = &resource.api;
        if api.group != "aquasecurity.github.io" {
            return None;
        }
        match (&resource.scope, api.kind.as_str(), api.plural.as_str()) {
            (Scope::Namespaced, "VulnerabilityReport", "vulnerabilityreports") => {
                Some(Self::Vulnerability)
            }
            (Scope::Namespaced, "ConfigAuditReport", "configauditreports") => {
                Some(Self::ConfigAudit)
            }
            (Scope::Namespaced, "InfraAssessmentReport", "infraassessmentreports") => {
                Some(Self::Infrastructure)
            }
            (Scope::Cluster, "ClusterInfraAssessmentReport", "clusterinfraassessmentreports") => {
                Some(Self::ClusterInfrastructure)
            }
            _ => None,
        }
    }

    pub fn is_infrastructure(self) -> bool {
        matches!(self, Self::Infrastructure | Self::ClusterInfrastructure)
    }

    fn malformed(self) -> TrivyReportError {
        match self {
            Self::Vulnerability => TrivyReportError::MalformedReport,
            Self::ConfigAudit => TrivyReportError::MalformedConfigAuditReport,
            Self::Infrastructure | Self::ClusterInfrastructure => {
                TrivyReportError::MalformedInfrastructureReport
            }
        }
    }
}

pub type VulnerabilityReportSummary = TrivyReportSummary;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrivyReportSummary {
    pub kind: TrivyReportKind,
    pub name: String,
    /// Empty for cluster-scoped reports.
    pub namespace: String,
    pub uid: String,
    pub api_version: String,
    pub counts: Option<SeverityCounts>,
    pub scanner: Option<ReportScanner>,
    pub updated_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    pub owner: Option<ReportOwner>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct SeverityCounts {
    pub critical_count: Option<u64>,
    pub high_count: Option<u64>,
    pub medium_count: Option<u64>,
    pub low_count: Option<u64>,
    pub unknown_count: Option<u64>,
    pub none_count: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportScanner {
    Trivy,
    TrivyOperator,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportOwner {
    Workload { kind: &'static str, name: String },
    Resource { kind: &'static str, name: String },
    Unknown,
}

#[derive(Debug, Error)]
pub enum TrivyReportError {
    #[error("The Trivy VulnerabilityReport has malformed summary or attribution fields.")]
    MalformedReport,
    #[error("The Trivy ConfigAuditReport has malformed summary or attribution fields.")]
    MalformedConfigAuditReport,
    #[error("The Trivy infrastructure assessment has malformed summary or attribution fields.")]
    MalformedInfrastructureReport,
    #[error(transparent)]
    Resource(#[from] GenericResourceError),
}

pub async fn describe_vulnerability_report(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<VulnerabilityReportSummary, TrivyReportError> {
    describe(
        &client(config).map_err(GenericResourceError::from)?,
        resource,
        selected,
    )
    .await
}

pub async fn describe_trivy_report(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<TrivyReportSummary, TrivyReportError> {
    describe_report(
        &client(config).map_err(GenericResourceError::from)?,
        resource,
        selected,
    )
    .await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<VulnerabilityReportSummary, TrivyReportError> {
    if TrivyReportKind::from_resource(resource) != Some(TrivyReportKind::Vulnerability) {
        return Err(GenericResourceError::InvalidDescriptor.into());
    }
    describe_report(client, resource, selected).await
}

pub(crate) async fn describe_report(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<TrivyReportSummary, TrivyReportError> {
    let kind =
        TrivyReportKind::from_resource(resource).ok_or(GenericResourceError::InvalidDescriptor)?;
    let uid = selected
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(GenericResourceError::InvalidSelection)?;
    let manifest = get_manifest(client, resource, selected).await?;
    let fields = &manifest["report"];
    if [fields, &fields["summary"], &fields["scanner"]]
        .into_iter()
        .any(|value| !value.is_null() && !value.is_object())
    {
        return Err(kind.malformed());
    }
    let scanner =
        Option::<ScannerFields>::deserialize(&fields["scanner"]).map_err(|_| kind.malformed())?;
    let counts = match kind {
        TrivyReportKind::Vulnerability => Option::<SeverityCounts>::deserialize(&fields["summary"]),
        TrivyReportKind::ConfigAudit
        | TrivyReportKind::Infrastructure
        | TrivyReportKind::ClusterInfrastructure => {
            Option::<AuditSeverityCounts>::deserialize(&fields["summary"]).map(|counts| {
                counts.map(|counts| SeverityCounts {
                    critical_count: counts.critical_count,
                    high_count: counts.high_count,
                    medium_count: counts.medium_count,
                    low_count: counts.low_count,
                    ..SeverityCounts::default()
                })
            })
        }
    }
    .map_err(|_| kind.malformed())?;
    let metadata = &manifest["metadata"];
    let namespace = selected.namespace.as_deref();
    let owner = report_owner(&metadata["ownerReferences"], kind).or_else(|| {
        if kind == TrivyReportKind::Vulnerability {
            None
        } else {
            label_owner(&metadata["labels"], namespace, kind)
        }
    });
    let (updated_at, created_at) = if kind.is_infrastructure() {
        (
            None,
            Option::<Timestamp>::deserialize(&metadata["creationTimestamp"])
                .map_err(|_| kind.malformed())?,
        )
    } else {
        (
            Option::<Timestamp>::deserialize(&fields["updateTimestamp"])
                .map_err(|_| kind.malformed())?,
            None,
        )
    };
    Ok(TrivyReportSummary {
        kind,
        name: selected.name.clone(),
        namespace: namespace.unwrap_or_default().into(),
        uid: uid.into(),
        api_version: resource.api.api_version.clone(),
        counts,
        scanner: scanner.and_then(|scanner| scanner.name).map(|name| {
            if name.eq_ignore_ascii_case("trivy") {
                ReportScanner::Trivy
            } else if kind != TrivyReportKind::Vulnerability
                && name.eq_ignore_ascii_case("trivy-operator")
            {
                ReportScanner::TrivyOperator
            } else {
                ReportScanner::Unknown
            }
        }),
        updated_at,
        created_at,
        owner,
    })
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct AuditSeverityCounts {
    critical_count: Option<u64>,
    high_count: Option<u64>,
    medium_count: Option<u64>,
    low_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct ScannerFields {
    name: Option<String>,
}

fn report_owner(references: &Value, report: TrivyReportKind) -> Option<ReportOwner> {
    if references.is_null() {
        return None;
    }
    let Some(references) = references.as_array() else {
        return Some(ReportOwner::Unknown);
    };
    let [owner] = references.as_slice() else {
        return (!references.is_empty()).then_some(ReportOwner::Unknown);
    };
    Some(match owner["apiVersion"].as_str() {
        Some(version) => recognized_owner(&owner["kind"], &owner["name"], Some(version), report),
        None => ReportOwner::Unknown,
    })
}

fn label_owner(
    labels: &Value,
    namespace: Option<&str>,
    report: TrivyReportKind,
) -> Option<ReportOwner> {
    let kind = &labels["trivy-operator.resource.kind"];
    let name = &labels["trivy-operator.resource.name"];
    let scope = &labels["trivy-operator.resource.namespace"];
    if [kind, name, scope].into_iter().all(Value::is_null) {
        return None;
    }
    let scope_matches = match namespace {
        Some(namespace) => scope.as_str() == Some(namespace),
        None => scope.is_null() || scope.as_str() == Some(""),
    };
    Some(if scope_matches {
        recognized_owner(kind, name, None, report)
    } else {
        ReportOwner::Unknown
    })
}

fn recognized_owner(
    kind: &Value,
    name: &Value,
    version: Option<&str>,
    report: TrivyReportKind,
) -> ReportOwner {
    let Some(name) = name.as_str().filter(|name| dns_subdomain(name)) else {
        return ReportOwner::Unknown;
    };
    if report == TrivyReportKind::ClusterInfrastructure {
        return if kind.as_str() == Some("Node") && version.is_none_or(|version| version == "v1") {
            ReportOwner::Resource {
                kind: "Node",
                name: name.into(),
            }
        } else {
            ReportOwner::Unknown
        };
    }
    let (kind, expected_version, workload) = match kind.as_str() {
        Some("Deployment") => ("Deployment", "apps/v1", true),
        Some("ReplicaSet") => ("ReplicaSet", "apps/v1", true),
        Some("StatefulSet") => ("StatefulSet", "apps/v1", true),
        Some("DaemonSet") => ("DaemonSet", "apps/v1", true),
        Some("Job") => ("Job", "batch/v1", true),
        Some("CronJob") => ("CronJob", "batch/v1", true),
        Some("Pod") => ("Pod", "v1", true),
        Some("Service") => ("Service", "v1", false),
        Some("ConfigMap") => ("ConfigMap", "v1", false),
        Some("Role") => ("Role", "rbac.authorization.k8s.io/v1", false),
        Some("RoleBinding") => ("RoleBinding", "rbac.authorization.k8s.io/v1", false),
        _ => return ReportOwner::Unknown,
    };
    if version.is_some_and(|version| version != expected_version) {
        return ReportOwner::Unknown;
    }
    if workload {
        ReportOwner::Workload {
            kind,
            name: name.into(),
        }
    } else if report == TrivyReportKind::ConfigAudit {
        ReportOwner::Resource {
            kind,
            name: name.into(),
        }
    } else {
        ReportOwner::Unknown
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;
    use crate::discovery::{ApiResource, verbs};

    const VERSION: &str = "aquasecurity.github.io/v1alpha2";
    const PATH: &str =
        "/apis/aquasecurity.github.io/v1alpha2/namespaces/team/vulnerabilityreports/web";

    fn fixture(response: Option<(StatusCode, Value)>) -> Client {
        fixture_at(PATH, response)
    }

    fn fixture_at(path: &'static str, response: Option<(StatusCode, Value)>) -> Client {
        let mut response = response;
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert!(request.uri().query().is_none());
                let (status, value) = response.take().expect("unexpected request");
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(value.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn resource() -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: "aquasecurity.github.io".into(),
                version: "v1alpha2".into(),
                api_version: VERSION.into(),
                plural: "vulnerabilityreports".into(),
                kind: "VulnerabilityReport".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }

    fn selection() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("report-uid".into()),
        }
    }

    fn report() -> Value {
        json!({
            "apiVersion": VERSION, "kind": "VulnerabilityReport",
            "metadata": {"name":"web","namespace":"team","uid":"report-uid"}
        })
    }

    async fn load(body: Value) -> Result<VulnerabilityReportSummary, TrivyReportError> {
        describe(
            &fixture(Some((StatusCode::OK, body))),
            &resource(),
            &selection(),
        )
        .await
    }

    #[tokio::test]
    async fn projects_only_counts_and_safe_attribution_from_the_explicit_report() {
        let mut body = report();
        body["metadata"]["annotations"] = json!({"fixture/secret":"private-annotation"});
        body["metadata"]["ownerReferences"] = json!([
            {"apiVersion":"apps/v1","kind":"ReplicaSet","name":"web-123","uid":"internal-owner-uid"}
        ]);
        body["report"] = json!({
            "summary": {"criticalCount":2,"highCount":0,"mediumCount":4,"lowCount":5,"unknownCount":6,"noneCount":7},
            "scanner": {"name":"Trivy","vendor":"private-vendor","version":"private-version"},
            "updateTimestamp": "2026-11-30T10:00:00Z",
            "registry": {"server":"private-credential@private-registry"},
            "artifact": {"repository":"private-image"},
            "vulnerabilities": [{"vulnerabilityID":"private-finding","severity":"CRITICAL"}]
        });
        let summary = load(body).await.unwrap();
        assert_eq!(summary.api_version, VERSION);
        assert_eq!(
            (
                summary.namespace.as_str(),
                summary.name.as_str(),
                summary.uid.as_str()
            ),
            ("team", "web", "report-uid")
        );
        assert_eq!(summary.scanner, Some(ReportScanner::Trivy));
        assert_eq!(
            summary.updated_at,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert_eq!(
            summary.owner,
            Some(ReportOwner::Workload {
                kind: "ReplicaSet",
                name: "web-123".into()
            })
        );
        assert!(!format!("{summary:?}").contains("private"));
        assert!(!format!("{summary:?}").contains("internal-owner-uid"));
        assert_eq!(
            summary.counts,
            Some(SeverityCounts {
                critical_count: Some(2),
                high_count: Some(0),
                medium_count: Some(4),
                low_count: Some(5),
                unknown_count: Some(6),
                none_count: Some(7),
            })
        );
    }

    #[tokio::test]
    async fn preserves_unreported_counts_and_redacts_unknown_attribution() {
        let absent = load(report()).await.unwrap();
        assert!(absent.counts.is_none() && absent.updated_at.is_none());
        assert!(absent.scanner.is_none() && absent.owner.is_none());

        let mut partial = report();
        partial["metadata"]["ownerReferences"] = json!([
            {"apiVersion":"fixture/v1","kind":"private-owner","name":"internal","uid":"private-owner-uid"}
        ]);
        partial["report"] = json!({
            "summary":{"lowCount":0},
            "scanner":{"name":"private-scanner"},
            "vulnerabilities":[{"severity":"HIGH"}]
        });
        let summary = load(partial).await.unwrap();
        assert_eq!(summary.scanner, Some(ReportScanner::Unknown));
        assert_eq!(summary.owner, Some(ReportOwner::Unknown));
        assert!(!format!("{summary:?}").contains("private"));
        let counts = summary.counts.unwrap();
        assert_eq!(counts.low_count, Some(0));
        assert_eq!(counts.high_count, None);
        assert_eq!(counts.unknown_count, None);
    }

    #[tokio::test]
    async fn distinguishes_missing_denied_and_malformed_responses() {
        for status in [StatusCode::NOT_FOUND, StatusCode::FORBIDDEN] {
            let error = describe(
                &fixture(Some((status, json!({"message":"private-api-error"})))),
                &resource(),
                &selection(),
            )
            .await
            .unwrap_err();
            match status {
                StatusCode::NOT_FOUND => assert!(matches!(
                    error,
                    TrivyReportError::Resource(GenericResourceError::NotFound)
                )),
                _ => assert!(matches!(
                    error,
                    TrivyReportError::Resource(GenericResourceError::Forbidden(verbs::GET))
                )),
            }
            assert!(!format!("{error:?} {error}").contains("private"));
        }
        for fields in [
            json!(["private-invalid-report"]),
            json!({"summary":[]}),
            json!({"summary":{"criticalCount":-1}}),
            json!({"summary":{"highCount":"private-invalid-count"}}),
            json!({"updateTimestamp":"private-invalid-timestamp"}),
        ] {
            let mut malformed = report();
            malformed["report"] = fields;
            let error = load(malformed).await.unwrap_err();
            assert!(matches!(error, TrivyReportError::MalformedReport));
            assert!(!format!("{error:?} {error}").contains("private"));
        }
    }

    #[tokio::test]
    async fn enforces_discovery_scope_and_exact_selected_identity() {
        let client = fixture(None);
        let scoped = resource();
        for selected in [
            GenericObjectSummary {
                uid: None,
                ..selection()
            },
            GenericObjectSummary {
                namespace: Some("other".into()),
                ..selection()
            },
        ] {
            assert!(matches!(
                describe(&client, &scoped, &selected).await,
                Err(TrivyReportError::Resource(
                    GenericResourceError::InvalidSelection
                ))
            ));
        }
        let cluster = DiscoveredResource {
            scope: Scope::Cluster,
            ..resource()
        };
        assert!(matches!(
            describe(&client, &cluster, &selection()).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::InvalidDescriptor
            ))
        ));
        let list_only = DiscoveredResource {
            read_verbs: vec![verbs::LIST],
            ..resource()
        };
        assert!(matches!(
            describe(&client, &list_only, &selection()).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::UnsupportedVerb(verbs::GET)
            ))
        ));

        for field in ["namespace", "name", "uid"] {
            let mut wrong = report();
            wrong["metadata"][field] = json!("replacement");
            assert!(matches!(
                load(wrong).await,
                Err(TrivyReportError::Resource(
                    GenericResourceError::InvalidResponse
                ))
            ));
        }
        let mut wrong_kind = report();
        wrong_kind["kind"] = json!("ConfigAuditReport");
        assert!(matches!(
            load(wrong_kind).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::InvalidResponse
            ))
        ));
    }
    const AUDIT_PATH: &str =
        "/apis/aquasecurity.github.io/v1alpha2/namespaces/team/configauditreports/web";

    fn audit_resource() -> DiscoveredResource {
        let mut resource = resource();
        resource.api.kind = "ConfigAuditReport".into();
        resource.api.plural = "configauditreports".into();
        resource
    }

    fn audit_report() -> Value {
        let mut body = report();
        body["kind"] = json!("ConfigAuditReport");
        body
    }

    async fn load_audit(body: Value) -> Result<TrivyReportSummary, TrivyReportError> {
        describe_report(
            &fixture_at(AUDIT_PATH, Some((StatusCode::OK, body))),
            &audit_resource(),
            &selection(),
        )
        .await
    }

    #[tokio::test]
    async fn audit_preserves_zero_and_missing_and_excludes_findings_and_configuration() {
        let empty = load_audit(audit_report()).await.unwrap();
        assert_eq!(empty.counts, None);
        assert_eq!(empty.scanner, None);
        assert_eq!(empty.owner, None);
        assert_eq!(empty.updated_at, None);

        let mut body = audit_report();
        body["metadata"]["ownerReferences"] = json!([
            {"apiVersion":"v1","kind":"ConfigMap","name":"web-config","uid":"fixture-sensitive"}
        ]);
        body["report"] = json!({
            "summary": {"criticalCount":0,"highCount":2,"lowCount":0,
                        "unknownCount":"fixture-sensitive","noneCount":999},
            "scanner": {"name":"trivy-operator","vendor":"fixture-sensitive","version":"fixture-sensitive"},
            "updateTimestamp": "2026-11-30T10:00:00Z",
            "checks": [{"checkID":"fixture-sensitive","messages":["fixture-sensitive"]}],
            "configuration": {"data":"fixture-sensitive"},
        });
        let summary = load_audit(body.clone()).await.unwrap();
        assert_eq!(summary.kind, TrivyReportKind::ConfigAudit);
        assert_eq!(summary.api_version, VERSION);
        assert_eq!(
            summary.counts,
            Some(SeverityCounts {
                critical_count: Some(0),
                high_count: Some(2),
                low_count: Some(0),
                ..SeverityCounts::default()
            })
        );
        assert_eq!(summary.scanner, Some(ReportScanner::TrivyOperator));
        assert_eq!(
            summary.owner,
            Some(ReportOwner::Resource {
                kind: "ConfigMap",
                name: "web-config".into()
            })
        );
        assert_eq!(
            summary.updated_at,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert!(!format!("{summary:?}").contains("fixture-sensitive"));

        body["report"]["summary"]["criticalCount"] = json!(-1);
        assert!(matches!(
            load_audit(body).await,
            Err(TrivyReportError::MalformedConfigAuditReport)
        ));
    }

    #[tokio::test]
    async fn audit_checks_discovered_scope_identity_and_validates_label_attribution() {
        let resource = audit_resource();
        let no_requests = fixture_at(AUDIT_PATH, None);
        let mut cluster = resource.clone();
        cluster.scope = Scope::Cluster;
        assert!(matches!(
            describe_report(&no_requests, &cluster, &selection()).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::InvalidDescriptor
            ))
        ));
        let no_uid = GenericObjectSummary {
            uid: None,
            ..selection()
        };
        assert!(matches!(
            describe_report(&no_requests, &resource, &no_uid).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::InvalidSelection
            ))
        ));
        let mut body = audit_report();
        body["metadata"]["uid"] = json!("replacement");
        assert!(matches!(
            load_audit(body).await,
            Err(TrivyReportError::Resource(
                GenericResourceError::InvalidResponse
            ))
        ));

        let mut body = audit_report();
        body["metadata"]["labels"] = json!({
            "trivy-operator.resource.kind": "ReplicaSet",
            "trivy-operator.resource.name": "web-123",
            "trivy-operator.resource.namespace": "team",
        });
        assert_eq!(
            load_audit(body.clone()).await.unwrap().owner,
            Some(ReportOwner::Workload {
                kind: "ReplicaSet",
                name: "web-123".into()
            })
        );
        body["metadata"]["labels"]["trivy-operator.resource.namespace"] = json!("other");
        assert_eq!(
            load_audit(body).await.unwrap().owner,
            Some(ReportOwner::Unknown)
        );
    }
    #[tokio::test]
    async fn infrastructure_reports_use_the_discovered_scope_and_project_only_documented_fields() {
        for (kind, plural, scope, path, owner_kind, owner_name, expected_owner) in [
            (
                "InfraAssessmentReport",
                "infraassessmentreports",
                Scope::Namespaced,
                "/apis/aquasecurity.github.io/v1alpha2/namespaces/team/infraassessmentreports/web",
                "Pod",
                "api-server",
                ReportOwner::Workload {
                    kind: "Pod",
                    name: "api-server".into(),
                },
            ),
            (
                "ClusterInfraAssessmentReport",
                "clusterinfraassessmentreports",
                Scope::Cluster,
                "/apis/aquasecurity.github.io/v1alpha2/clusterinfraassessmentreports/web",
                "Node",
                "worker-1",
                ReportOwner::Resource {
                    kind: "Node",
                    name: "worker-1".into(),
                },
            ),
        ] {
            let mut descriptor = resource();
            descriptor.api.kind = kind.into();
            descriptor.api.plural = plural.into();
            descriptor.scope = scope.clone();
            let mut selection = selection();
            let mut body = report();
            body["kind"] = json!(kind);
            if scope == Scope::Cluster {
                selection.namespace = None;
                body["metadata"]
                    .as_object_mut()
                    .unwrap()
                    .remove("namespace");
            }
            body["metadata"]["creationTimestamp"] = json!("2026-11-30T10:00:00Z");
            body["metadata"]["ownerReferences"] = json!([
                {"apiVersion":"v1","kind":owner_kind,"name":owner_name,"uid":"fixture-sensitive"}
            ]);
            body["report"] = json!({
                "summary": {"criticalCount":0,"highCount":2,"lowCount":0,
                            "unknownCount":"fixture-sensitive","noneCount":999},
                "scanner": {"name":"Trivy","vendor":"fixture-sensitive","version":"fixture-sensitive"},
                "updateTimestamp":"fixture-sensitive",
                "checks": [{"checkID":"fixture-sensitive","messages":["fixture-sensitive"]}],
                "configuration": {"data":"fixture-sensitive"},
            });
            let client = fixture_at(path, Some((StatusCode::OK, body.clone())));
            let summary = describe_report(&client, &descriptor, &selection)
                .await
                .unwrap();
            assert!(summary.kind.is_infrastructure());
            assert_eq!(
                summary.namespace,
                selection.namespace.as_deref().unwrap_or_default()
            );
            assert_eq!(
                summary.counts,
                Some(SeverityCounts {
                    critical_count: Some(0),
                    high_count: Some(2),
                    low_count: Some(0),
                    ..SeverityCounts::default()
                })
            );
            assert_eq!(summary.scanner, Some(ReportScanner::Trivy));
            assert_eq!(summary.owner, Some(expected_owner));
            assert_eq!(
                summary.created_at,
                Some("2026-11-30T10:00:00Z".parse().unwrap())
            );
            assert_eq!(summary.updated_at, None);
            assert!(!format!("{summary:?}").contains("fixture-sensitive"));

            let mut wrong_scope = descriptor.clone();
            wrong_scope.scope = if scope == Scope::Cluster {
                Scope::Namespaced
            } else {
                Scope::Cluster
            };
            let never = fixture_at(path, None);
            assert!(matches!(
                describe_report(&never, &wrong_scope, &selection).await,
                Err(TrivyReportError::Resource(
                    GenericResourceError::InvalidDescriptor
                ))
            ));
            let wrong_namespace = GenericObjectSummary {
                namespace: Some("other".into()),
                ..selection.clone()
            };
            assert!(matches!(
                describe_report(&never, &descriptor, &wrong_namespace).await,
                Err(TrivyReportError::Resource(
                    GenericResourceError::InvalidSelection
                ))
            ));

            body["metadata"]["uid"] = json!("replacement");
            let client = fixture_at(path, Some((StatusCode::OK, body)));
            assert!(matches!(
                describe_report(&client, &descriptor, &selection).await,
                Err(TrivyReportError::Resource(
                    GenericResourceError::InvalidResponse
                ))
            ));
        }
    }

    #[tokio::test]
    async fn cluster_infrastructure_does_not_publish_namespace_labels_or_unknown_owners() {
        let mut resource = resource();
        resource.api.kind = "ClusterInfraAssessmentReport".into();
        resource.api.plural = "clusterinfraassessmentreports".into();
        resource.scope = Scope::Cluster;
        let selected = GenericObjectSummary {
            namespace: None,
            ..selection()
        };
        let path = "/apis/aquasecurity.github.io/v1alpha2/clusterinfraassessmentreports/web";
        let mut body = json!({"apiVersion":VERSION,"kind":"ClusterInfraAssessmentReport",
            "metadata":{"name":"web","uid":"report-uid"},
            "report":{"scanner":{"name":"fixture-sensitive"}}});
        body["metadata"]["labels"] = json!({
            "trivy-operator.resource.kind":"Node", "trivy-operator.resource.name":"worker-1",
            "trivy-operator.resource.namespace":"team"
        });
        let client = fixture_at(path, Some((StatusCode::OK, body.clone())));
        let summary = describe_report(&client, &resource, &selected)
            .await
            .unwrap();
        assert_eq!(summary.owner, Some(ReportOwner::Unknown));
        assert_eq!(summary.scanner, Some(ReportScanner::Unknown));
        assert_eq!(summary.counts, None);
        assert_eq!(summary.created_at, None);
        assert!(!format!("{summary:?}").contains("fixture-sensitive"));

        body["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("trivy-operator.resource.namespace");
        let client = fixture_at(path, Some((StatusCode::OK, body)));
        assert_eq!(
            describe_report(&client, &resource, &selected)
                .await
                .unwrap()
                .owner,
            Some(ReportOwner::Resource {
                kind: "Node",
                name: "worker-1".into()
            })
        );
    }
}
