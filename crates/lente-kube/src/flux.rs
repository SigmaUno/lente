use k8s_openapi::jiff::Timestamp;
use kube::{Client, Config};
use serde_json::Value;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, dns_label, dns_subdomain, valid_resource_uid},
};

const DEPENDENCY_LIMIT: usize = 64;
const WORKLOAD_CONDITION_TYPES: &[&str] = &[
    "Ready",
    "Reconciling",
    "Stalled",
    "Healthy",
    "Released",
    "TestSuccess",
    "Remediated",
];

const SOURCE_CONDITION_TYPES: &[&str] = &[
    "Ready",
    "Reconciling",
    "Stalled",
    "ArtifactInStorage",
    "ArtifactOutdated",
    "FetchFailed",
    "BuildFailed",
    "StorageOperationFailed",
    "SourceVerified",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FluxKind {
    Kustomization,
    HelmRelease,
    GitRepository,
    OCIRepository,
    HelmRepository,
    HelmChart,
    Bucket,
}

impl FluxKind {
    pub fn from_resource(resource: &DiscoveredResource) -> Option<Self> {
        let api = &resource.api;
        if resource.scope != Scope::Namespaced {
            return None;
        }
        match (api.group.as_str(), api.kind.as_str(), api.plural.as_str()) {
            ("kustomize.toolkit.fluxcd.io", "Kustomization", "kustomizations") => {
                Some(Self::Kustomization)
            }
            ("helm.toolkit.fluxcd.io", "HelmRelease", "helmreleases") => Some(Self::HelmRelease),
            ("source.toolkit.fluxcd.io", "GitRepository", "gitrepositories") => {
                Some(Self::GitRepository)
            }
            ("source.toolkit.fluxcd.io", "OCIRepository", "ocirepositories") => {
                Some(Self::OCIRepository)
            }
            ("source.toolkit.fluxcd.io", "HelmRepository", "helmrepositories") => {
                Some(Self::HelmRepository)
            }
            ("source.toolkit.fluxcd.io", "HelmChart", "helmcharts") => Some(Self::HelmChart),
            ("source.toolkit.fluxcd.io", "Bucket", "buckets") => Some(Self::Bucket),
            _ => None,
        }
    }

    pub fn is_source(self) -> bool {
        !matches!(self, Self::Kustomization | Self::HelmRelease)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FluxSummary {
    pub selected: GenericObjectSummary,
    pub api_version: String,
    pub kind: FluxKind,
    pub suspended: Option<bool>,
    pub observed_generation: Option<u64>,
    pub conditions: Vec<FluxCondition>,
    pub source: Option<FluxReference>,
    pub dependencies: Vec<FluxReference>,
    pub dependencies_truncated: bool,
}

impl FluxSummary {
    pub fn condition_status(&self, kind: &str) -> Option<FluxConditionStatus> {
        self.conditions
            .iter()
            .find(|condition| condition.kind == kind)
            .map(|condition| condition.status)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FluxConditionStatus {
    True,
    False,
    Unknown,
    Unreported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FluxCondition {
    pub kind: &'static str,
    pub status: FluxConditionStatus,
    pub observed_generation: Option<u64>,
    pub last_transition_time: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FluxReference {
    pub kind: &'static str,
    pub name: String,
    /// Namespace when explicitly declared in the reference.
    pub namespace: Option<String>,
}

pub async fn describe_flux(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<FluxSummary, GenericResourceError> {
    describe(&client(config)?, resource, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<FluxSummary, GenericResourceError> {
    let kind = FluxKind::from_resource(resource).ok_or(GenericResourceError::InvalidDescriptor)?;
    if !selected.uid.as_deref().is_some_and(valid_resource_uid) {
        return Err(GenericResourceError::InvalidSelection);
    }
    let manifest = get_manifest(client, resource, selected).await?;
    let spec = &manifest["spec"];
    let status = &manifest["status"];
    let (dependency_kind, source) = match kind {
        FluxKind::Kustomization => (
            Some("Kustomization"),
            source_ref(
                &spec["sourceRef"],
                &[
                    "GitRepository",
                    "OCIRepository",
                    "Bucket",
                    "ExternalArtifact",
                ],
            ),
        ),
        FluxKind::HelmRelease => (
            Some("HelmRelease"),
            source_ref(
                &spec["chartRef"],
                &["OCIRepository", "HelmChart", "ExternalArtifact"],
            )
            .or_else(|| {
                source_ref(
                    &spec["chart"]["spec"]["sourceRef"],
                    &["HelmRepository", "GitRepository", "Bucket"],
                )
            }),
        ),
        _ => (None, None),
    };
    let (dependencies, dependencies_truncated) = dependency_kind.map_or_else(
        || (Vec::new(), false),
        |kind| {
            let declared = entries(&spec["dependsOn"]);
            (
                declared
                    .iter()
                    .take(DEPENDENCY_LIMIT)
                    .filter_map(|entry| object_ref(entry, kind))
                    .collect(),
                declared.len() > DEPENDENCY_LIMIT,
            )
        },
    );
    let condition_types = if kind.is_source() {
        SOURCE_CONDITION_TYPES
    } else {
        WORKLOAD_CONDITION_TYPES
    };
    Ok(FluxSummary {
        selected: selected.clone(),
        api_version: resource.api.api_version.clone(),
        kind,
        suspended: spec["suspend"].as_bool(),
        observed_generation: status["observedGeneration"].as_u64(),
        conditions: conditions(&status["conditions"], condition_types),
        source,
        dependencies,
        dependencies_truncated,
    })
}

fn entries(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn conditions(value: &Value, kinds: &[&'static str]) -> Vec<FluxCondition> {
    let conditions = entries(value);
    kinds
        .iter()
        .filter_map(|&kind| {
            let condition = conditions
                .iter()
                .find(|value| value["type"].as_str() == Some(kind))?;
            let code = &condition["status"];
            let status = match code.as_str() {
                Some("True") => FluxConditionStatus::True,
                Some("False") => FluxConditionStatus::False,
                None if code.is_null() => FluxConditionStatus::Unreported,
                _ => FluxConditionStatus::Unknown,
            };
            Some(FluxCondition {
                kind,
                status,
                observed_generation: condition["observedGeneration"].as_u64(),
                last_transition_time: condition["lastTransitionTime"]
                    .as_str()
                    .and_then(|time| time.parse().ok()),
            })
        })
        .collect()
}

fn source_ref(value: &Value, kinds: &[&'static str]) -> Option<FluxReference> {
    let kind = value["kind"].as_str()?;
    object_ref(
        value,
        kinds.iter().copied().find(|&allowed| allowed == kind)?,
    )
}

fn object_ref(value: &Value, kind: &'static str) -> Option<FluxReference> {
    let name = value["name"].as_str().filter(|name| dns_subdomain(name))?;
    let namespace = match &value["namespace"] {
        Value::Null => None,
        Value::String(namespace) if namespace.len() <= 63 && dns_label(namespace) => {
            Some(namespace.clone())
        }
        _ => return None,
    };
    Some(FluxReference {
        kind,
        name: name.into(),
        namespace,
    })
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

    fn fixture(path: &'static str, response: Option<(StatusCode, Value)>) -> Client {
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

    const KUSTOMIZATION: &str =
        "/apis/kustomize.toolkit.fluxcd.io/v1/namespaces/team/kustomizations/web";
    const HELM_RELEASE: &str =
        "/apis/helm.toolkit.fluxcd.io/v2beta2/namespaces/team/helmreleases/web";

    fn resource(kind: FluxKind) -> DiscoveredResource {
        let (group, version, kind, plural) = match kind {
            FluxKind::Kustomization => (
                "kustomize.toolkit.fluxcd.io",
                "v1",
                "Kustomization",
                "kustomizations",
            ),
            FluxKind::HelmRelease => (
                "helm.toolkit.fluxcd.io",
                "v2beta2",
                "HelmRelease",
                "helmreleases",
            ),
            FluxKind::GitRepository => (
                "source.toolkit.fluxcd.io",
                "v1",
                "GitRepository",
                "gitrepositories",
            ),
            FluxKind::OCIRepository => (
                "source.toolkit.fluxcd.io",
                "v1beta2",
                "OCIRepository",
                "ocirepositories",
            ),
            FluxKind::HelmRepository => (
                "source.toolkit.fluxcd.io",
                "v1",
                "HelmRepository",
                "helmrepositories",
            ),
            FluxKind::HelmChart => (
                "source.toolkit.fluxcd.io",
                "v1beta2",
                "HelmChart",
                "helmcharts",
            ),
            FluxKind::Bucket => ("source.toolkit.fluxcd.io", "v1", "Bucket", "buckets"),
        };
        DiscoveredResource {
            api: ApiResource {
                group: group.into(),
                version: version.into(),
                api_version: format!("{group}/{version}"),
                kind: kind.into(),
                plural: plural.into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }

    fn object(resource: &DiscoveredResource) -> Value {
        json!({
            "apiVersion": resource.api.api_version, "kind": resource.api.kind,
            "metadata": {"name":"web", "namespace":"team", "uid":"uid-web"},
        })
    }

    fn selected() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("uid-web".into()),
        }
    }

    #[tokio::test]
    async fn kustomization_returns_bounded_status_and_declared_references() {
        let resource = resource(FluxKind::Kustomization);
        let mut object = object(&resource);
        let mut dependencies = vec![
            json!({"name":"controller", "namespace":"infra", "readyExpr":"fixture-sensitive"});
            DEPENDENCY_LIMIT
        ];
        dependencies[1] = json!({"name":"https://fixture-sensitive.example"});
        dependencies[2] = json!({"name":"valid", "namespace":"fixture-sensitive/path"});
        dependencies.push(json!({"name":"outside-limit"}));
        object["spec"] = json!({
            "suspend": false,
            "sourceRef": {"kind":"GitRepository","name":"base","namespace":"flux-system","url":"https://fixture-sensitive.example"},
            "dependsOn": dependencies,
            "postBuild": {"substitute": {"TOKEN":"fixture-sensitive"}},
        });
        object["status"] = json!({
            "observedGeneration": 7,
            "conditions": [
                {"type":"Ready","status":"False","observedGeneration":7,"lastTransitionTime":"2026-11-30T10:00:00Z","message":"fixture-sensitive"},
                {"type":"Reconciling","status":"True","reason":"fixture-sensitive"},
                {"type":"fixture-sensitive","status":"True"},
            ]
        });
        let client = fixture(KUSTOMIZATION, Some((StatusCode::OK, object)));
        let details = describe(&client, &resource, &selected()).await.unwrap();
        assert_eq!(details.kind, FluxKind::Kustomization);
        assert_eq!(details.api_version, resource.api.api_version);
        assert_eq!(details.observed_generation, Some(7));
        assert_eq!(details.suspended, Some(false));
        assert_eq!(
            details.condition_status("Ready"),
            Some(FluxConditionStatus::False)
        );
        assert_eq!(
            details.condition_status("Reconciling"),
            Some(FluxConditionStatus::True)
        );
        assert_eq!(details.condition_status("Stalled"), None);
        assert_eq!(details.conditions.len(), 2);
        assert_eq!(details.conditions[0].observed_generation, Some(7));
        assert_eq!(
            details.conditions[0].last_transition_time,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert_eq!(
            details.source,
            Some(FluxReference {
                kind: "GitRepository",
                name: "base".into(),
                namespace: Some("flux-system".into()),
            })
        );
        assert!(details.dependencies_truncated);
        assert_eq!(details.dependencies.len(), DEPENDENCY_LIMIT - 2);
        assert_eq!(details.dependencies[0].kind, "Kustomization");
        assert_eq!(details.dependencies[0].namespace.as_deref(), Some("infra"));
        assert!(!format!("{details:?}").contains("fixture-sensitive"));
    }

    #[tokio::test]
    async fn helm_release_handles_both_source_forms_and_unreported_status() {
        let resource = resource(FluxKind::HelmRelease);
        for (spec, kind) in [
            (
                json!({"chartRef":{"kind":"OCIRepository","name":"charts"}}),
                "OCIRepository",
            ),
            (
                json!({"chart":{"spec":{"sourceRef":{"kind":"HelmRepository","name":"charts"}}}}),
                "HelmRepository",
            ),
        ] {
            let mut object = object(&resource);
            object["spec"] = spec;
            object["spec"]["values"] = json!({"password":"fixture-sensitive"});
            object["spec"]["valuesFrom"] = json!([{"kind":"Secret","name":"fixture-sensitive"}]);
            object["spec"]["dependsOn"] = json!([{"name":"foundation"}]);
            let client = fixture(HELM_RELEASE, Some((StatusCode::OK, object)));
            let details = describe(&client, &resource, &selected()).await.unwrap();
            assert_eq!(details.kind, FluxKind::HelmRelease);
            assert_eq!(details.condition_status("Ready"), None);
            assert_eq!(details.observed_generation, None);
            assert_eq!(details.suspended, None);
            assert_eq!(
                details.source,
                Some(FluxReference {
                    kind,
                    name: "charts".into(),
                    namespace: None
                })
            );
            assert_eq!(details.dependencies[0].kind, "HelmRelease");
            assert!(!format!("{details:?}").contains("fixture-sensitive"));
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_or_replaced_objects_and_preserves_safe_read_errors() {
        let resource = resource(FluxKind::HelmRelease);
        let mut invalid = resource.clone();
        invalid.scope = Scope::Cluster;
        let never = fixture(HELM_RELEASE, None);
        assert!(matches!(
            describe(&never, &invalid, &selected()).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        for selection in [
            GenericObjectSummary {
                namespace: Some("other".into()),
                ..selected()
            },
            GenericObjectSummary {
                uid: None,
                ..selected()
            },
        ] {
            assert!(matches!(
                describe(&never, &resource, &selection).await,
                Err(GenericResourceError::InvalidSelection)
            ));
        }

        let mut replaced = object(&resource);
        replaced["metadata"]["uid"] = json!("replacement");
        let client = fixture(HELM_RELEASE, Some((StatusCode::OK, replaced)));
        assert!(matches!(
            describe(&client, &resource, &selected()).await,
            Err(GenericResourceError::InvalidResponse)
        ));

        let client = fixture(
            HELM_RELEASE,
            Some((
                StatusCode::FORBIDDEN,
                json!({"message":"fixture-sensitive"}),
            )),
        );
        let error = describe(&client, &resource, &selected()).await.unwrap_err();
        assert!(matches!(error, GenericResourceError::Forbidden(verbs::GET)));
        assert!(!error.to_string().contains("fixture-sensitive"));
    }
    #[tokio::test]
    async fn served_sources_project_only_curated_status_and_never_read_references() {
        for (kind, path) in [
            (
                FluxKind::GitRepository,
                "/apis/source.toolkit.fluxcd.io/v1/namespaces/team/gitrepositories/web",
            ),
            (
                FluxKind::OCIRepository,
                "/apis/source.toolkit.fluxcd.io/v1beta2/namespaces/team/ocirepositories/web",
            ),
            (
                FluxKind::HelmRepository,
                "/apis/source.toolkit.fluxcd.io/v1/namespaces/team/helmrepositories/web",
            ),
            (
                FluxKind::HelmChart,
                "/apis/source.toolkit.fluxcd.io/v1beta2/namespaces/team/helmcharts/web",
            ),
            (
                FluxKind::Bucket,
                "/apis/source.toolkit.fluxcd.io/v1/namespaces/team/buckets/web",
            ),
        ] {
            let resource = resource(kind);
            let mut manifest = object(&resource);
            manifest["spec"] = json!({
                "suspend": true,
                "url": "https://fixture-sensitive.example",
                "secretRef": {"name":"fixture-sensitive"},
                "valuesFiles": ["fixture-sensitive"],
                "sourceRef": {"kind":"HelmRepository","name":"fixture-sensitive"},
                "dependsOn": [{"name":"fixture-sensitive"}],
            });
            manifest["status"] = json!({
                "observedGeneration": 9,
                "artifact": {"url":"https://fixture-sensitive.example", "path":"fixture-sensitive"},
                "conditions": [
                    {"type":"Ready", "status":"Unknown", "message":"fixture-sensitive"},
                    {"type":"Reconciling", "reason":"fixture-sensitive"},
                    {"type":"ArtifactInStorage", "status":"True", "observedGeneration":9,
                     "lastTransitionTime":"2026-11-30T10:00:00Z"},
                    {"type":"FetchFailed", "status":"False"},
                    {"type":"fixture-sensitive", "status":"True"},
                ]
            });
            let client = fixture(path, Some((StatusCode::OK, manifest)));
            let summary = describe(&client, &resource, &selected()).await.unwrap();
            assert_eq!(summary.kind, kind);
            assert_eq!(summary.api_version, resource.api.api_version);
            assert_eq!(summary.suspended, Some(true));
            assert_eq!(summary.observed_generation, Some(9));
            assert_eq!(
                summary.condition_status("Ready"),
                Some(FluxConditionStatus::Unknown)
            );
            assert_eq!(
                summary.condition_status("Reconciling"),
                Some(FluxConditionStatus::Unreported)
            );
            assert_eq!(summary.condition_status("Stalled"), None);
            assert_eq!(
                summary.condition_status("FetchFailed"),
                Some(FluxConditionStatus::False)
            );
            let artifact = summary
                .conditions
                .iter()
                .find(|condition| condition.kind == "ArtifactInStorage")
                .unwrap();
            assert_eq!(artifact.status, FluxConditionStatus::True);
            assert_eq!(artifact.observed_generation, Some(9));
            assert_eq!(
                artifact.last_transition_time,
                Some("2026-11-30T10:00:00Z".parse().unwrap())
            );
            assert!(
                summary.source.is_none()
                    && summary.dependencies.is_empty()
                    && !summary.dependencies_truncated
            );
            assert!(!format!("{summary:?}").contains("fixture-sensitive"));
        }
    }

    #[tokio::test]
    async fn a_source_with_no_status_is_unreported_and_replacement_is_rejected() {
        let resource = resource(FluxKind::GitRepository);
        let path = "/apis/source.toolkit.fluxcd.io/v1/namespaces/team/gitrepositories/web";
        let mut manifest = object(&resource);
        let client = fixture(path, Some((StatusCode::OK, manifest.clone())));
        let summary = describe(&client, &resource, &selected()).await.unwrap();
        assert_eq!(summary.suspended, None);
        assert_eq!(summary.observed_generation, None);
        assert!(summary.conditions.is_empty());

        manifest["metadata"]["uid"] = json!("replacement");
        let client = fixture(path, Some((StatusCode::OK, manifest)));
        assert!(matches!(
            describe(&client, &resource, &selected()).await,
            Err(GenericResourceError::InvalidResponse)
        ));
        let no_uid = GenericObjectSummary {
            uid: None,
            ..selected()
        };
        assert!(matches!(
            describe(&fixture(path, None), &resource, &no_uid).await,
            Err(GenericResourceError::InvalidSelection)
        ));
    }
}
