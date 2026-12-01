use k8s_openapi::serde::{Deserialize, de::DeserializeOwned};
use kube::{Client, Config};
use serde_json::Value;
use thiserror::Error;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, valid_resource_uid},
};

const GROUP: &str = "gateway.networking.k8s.io";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayApiSummary {
    pub object: GenericObjectSummary,
    pub api_version: String,
    pub details: GatewayApiDetails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayApiDetails {
    Gateway(Option<GatewayStatus>),
    HttpRoute(HttpRouteSummary),
    GrpcRoute(RouteSummary),
    TcpRoute(RouteSummary),
    TlsRoute(RouteSummary),
    UdpRoute(RouteSummary),
    GatewayClass(GatewayClassSummary),
    ReferenceGrant(ReferenceGrantSummary),
    BackendTlsPolicy(BackendTlsPolicySummary),
}

impl GatewayApiDetails {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Gateway(_) => "Gateway",
            Self::HttpRoute(_) => "HTTPRoute",
            Self::GrpcRoute(_) => "GRPCRoute",
            Self::TcpRoute(_) => "TCPRoute",
            Self::TlsRoute(_) => "TLSRoute",
            Self::UdpRoute(_) => "UDPRoute",
            Self::GatewayClass(_) => "GatewayClass",
            Self::ReferenceGrant(_) => "ReferenceGrant",
            Self::BackendTlsPolicy(_) => "BackendTLSPolicy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayClassSummary {
    pub controller_name: Option<String>,
    pub accepted: Option<GatewayCondition>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct ReferenceGrantSummary {
    pub from: Option<Vec<GrantSource>>,
    pub to: Option<Vec<GrantTarget>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct GrantSource {
    pub group: String,
    pub kind: String,
    pub namespace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct GrantTarget {
    pub group: String,
    pub kind: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendTlsPolicySummary {
    pub target_refs: Option<Vec<ParentReference>>,
    pub ancestors: Option<Vec<PolicyAncestorStatus>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct PolicyAncestorStatus {
    pub ancestor_ref: ParentReference,
    pub controller_name: String,
    pub conditions: Option<Vec<GatewayCondition>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct GatewayStatus {
    pub conditions: Option<Vec<GatewayCondition>>,
    pub listeners: Option<Vec<ListenerStatus>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct ListenerStatus {
    pub name: String,
    pub attached_routes: Option<u32>,
    pub supported_kinds: Option<Vec<RouteKind>>,
    pub conditions: Option<Vec<GatewayCondition>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct RouteKind {
    pub group: Option<String>,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSummary {
    pub parent_refs: Option<Vec<ParentReference>>,
    pub parents: Option<Vec<RouteParentStatus>>,
}

pub type HttpRouteSummary = RouteSummary;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct ParentReference {
    pub group: Option<String>,
    pub kind: Option<String>,
    pub namespace: Option<String>,
    pub name: String,
    pub section_name: Option<String>,
    pub port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct RouteParentStatus {
    pub parent_ref: ParentReference,
    pub controller_name: String,
    pub conditions: Option<Vec<GatewayCondition>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct GatewayCondition {
    #[serde(rename = "type")]
    pub condition_type: String,
    pub status: ConditionStatus,
    pub reason: Option<String>,
    pub observed_generation: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub enum ConditionStatus {
    True,
    False,
    Unknown,
}

#[derive(Debug, Error)]
pub enum GatewayApiError {
    #[error("Select a supported discovered Gateway API resource in its declared scope.")]
    UnsupportedResource,
    #[error("The Kubernetes API returned malformed Gateway API summary fields.")]
    InvalidSummary,
    #[error(transparent)]
    Read(#[from] GenericResourceError),
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct RouteSpec {
    parent_refs: Option<Vec<ParentReference>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct RouteStatus {
    parents: Option<Vec<RouteParentStatus>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct GatewayClassSpec {
    controller_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct GatewayClassStatus {
    conditions: Option<Vec<GatewayCondition>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct BackendTlsSpec {
    target_ref: Option<ParentReference>,
    target_refs: Option<Vec<ParentReference>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct BackendTlsStatus {
    ancestors: Option<Vec<PolicyAncestorStatus>>,
}

pub async fn describe_gateway_api(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<GatewayApiSummary, GatewayApiError> {
    let client = client(config).map_err(GenericResourceError::from)?;
    describe(&client, resource, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<GatewayApiSummary, GatewayApiError> {
    let api = &resource.api;
    if !supports_gateway_summary(resource) {
        return Err(GatewayApiError::UnsupportedResource);
    }
    if !selected.uid.as_deref().is_some_and(valid_resource_uid) {
        return Err(GenericResourceError::InvalidSelection.into());
    }
    let manifest = get_manifest(client, resource, selected).await?;
    let spec = &manifest["spec"];
    let status = &manifest["status"];
    let details = match api.kind.as_str() {
        "Gateway" => GatewayApiDetails::Gateway(optional_object(status)?),
        "HTTPRoute" => GatewayApiDetails::HttpRoute(route_summary(spec, status)?),
        "GRPCRoute" => GatewayApiDetails::GrpcRoute(route_summary(spec, status)?),
        "TCPRoute" => GatewayApiDetails::TcpRoute(route_summary(spec, status)?),
        "TLSRoute" => GatewayApiDetails::TlsRoute(route_summary(spec, status)?),
        "UDPRoute" => GatewayApiDetails::UdpRoute(route_summary(spec, status)?),
        "GatewayClass" => GatewayApiDetails::GatewayClass(GatewayClassSummary {
            controller_name: optional_object::<GatewayClassSpec>(spec)?
                .and_then(|spec| spec.controller_name),
            accepted: optional_object::<GatewayClassStatus>(status)?
                .and_then(|status| status.conditions)
                .and_then(|conditions| {
                    conditions
                        .into_iter()
                        .find(|condition| condition.condition_type == "Accepted")
                }),
        }),
        "ReferenceGrant" => {
            GatewayApiDetails::ReferenceGrant(optional_object(spec)?.unwrap_or_default())
        }
        "BackendTLSPolicy" => GatewayApiDetails::BackendTlsPolicy(BackendTlsPolicySummary {
            target_refs: optional_object::<BackendTlsSpec>(spec)?.and_then(|spec| {
                if api.version == "v1alpha2" {
                    spec.target_ref.map(|target| vec![target])
                } else {
                    spec.target_refs
                }
            }),
            ancestors: optional_object::<BackendTlsStatus>(status)?
                .and_then(|status| status.ancestors),
        }),
        _ => return Err(GatewayApiError::UnsupportedResource),
    };

    Ok(GatewayApiSummary {
        object: selected.clone(),
        api_version: api.api_version.clone(),
        details,
    })
}

pub fn supports_gateway_summary(resource: &DiscoveredResource) -> bool {
    let api = &resource.api;
    api.group == GROUP
        && api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
        && matches!(
            (api.kind.as_str(), api.plural.as_str(), &resource.scope),
            ("Gateway", "gateways", Scope::Namespaced)
                | ("HTTPRoute", "httproutes", Scope::Namespaced)
                | ("GRPCRoute", "grpcroutes", Scope::Namespaced)
                | ("TCPRoute", "tcproutes", Scope::Namespaced)
                | ("TLSRoute", "tlsroutes", Scope::Namespaced)
                | ("UDPRoute", "udproutes", Scope::Namespaced)
                | ("GatewayClass", "gatewayclasses", Scope::Cluster)
                | ("ReferenceGrant", "referencegrants", Scope::Namespaced)
                | ("BackendTLSPolicy", "backendtlspolicies", Scope::Namespaced)
        )
}

fn route_summary(spec: &Value, status: &Value) -> Result<RouteSummary, GatewayApiError> {
    Ok(RouteSummary {
        parent_refs: optional_object::<RouteSpec>(spec)?.and_then(|spec| spec.parent_refs),
        parents: optional_object::<RouteStatus>(status)?.and_then(|status| status.parents),
    })
}

fn optional_object<T: DeserializeOwned>(value: &Value) -> Result<Option<T>, GatewayApiError> {
    if !value.is_null() && !value.is_object() {
        return Err(GatewayApiError::InvalidSummary);
    }
    Option::deserialize(value).map_err(|_| GatewayApiError::InvalidSummary)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http::{Method, Request, Response, StatusCode};
    use kube::{
        client::Body,
        discovery::{ApiResource, verbs},
    };
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const GATEWAY: &str = "/apis/gateway.networking.k8s.io/v1/namespaces/team/gateways/edge";
    const ROUTE: &str = "/apis/gateway.networking.k8s.io/v1beta1/namespaces/team/httproutes/edge";

    fn fixture(path: &'static str, mut response: Option<(StatusCode, Value)>) -> Client {
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (status, body) = response.take().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), None);
                async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        )
    }

    fn descriptor(kind: &str, plural: &str, version: &str) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: GROUP.into(),
                version: version.into(),
                api_version: format!("{GROUP}/{version}"),
                kind: kind.into(),
                plural: plural.into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }

    fn selection() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "edge".into(),
            namespace: Some("team".into()),
            uid: Some("selected-uid".into()),
        }
    }

    fn object(resource: &DiscoveredResource) -> Value {
        json!({
            "apiVersion": resource.api.api_version,
            "kind": resource.api.kind,
            "metadata": {"namespace": "team", "name": "edge", "uid": "selected-uid"}
        })
    }

    #[tokio::test]
    async fn reads_gateway_listener_status_and_distinguishes_missing_unknown_and_zero() {
        let gateway = descriptor("Gateway", "gateways", "v1");
        let mut manifest = object(&gateway);
        let client = fixture(GATEWAY, Some((StatusCode::OK, manifest.clone())));
        let missing = describe(&client, &gateway, &selection()).await.unwrap();
        assert_eq!(missing.details, GatewayApiDetails::Gateway(None));

        manifest["spec"] = json!({"listeners": [{"tls": {"certificateRefs": [
            {"kind": "Secret", "name": "private-tls"}
        ]}}]});
        manifest["status"] = json!({
            "conditions": [
                {"type": "Programmed", "status": "Unknown", "reason": "Pending", "observedGeneration": 3}
            ],
            "listeners": [
                {"name": "https", "attachedRoutes": 0, "supportedKinds": [{"kind": "HTTPRoute"}],
                 "conditions": [{"type": "ResolvedRefs", "status": "False", "reason": "InvalidCertificateRef"}]},
                {"name": "http", "conditions": []}
            ],
        });
        let client = fixture(GATEWAY, Some((StatusCode::OK, manifest)));
        let summary = describe(&client, &gateway, &selection()).await.unwrap();
        assert_eq!(summary.object, selection());
        assert_eq!(summary.api_version, gateway.api.api_version);
        let GatewayApiDetails::Gateway(Some(status)) = summary.details else {
            panic!("expected Gateway status");
        };
        let conditions = status.conditions.unwrap();
        assert_eq!(conditions[0].status, ConditionStatus::Unknown);
        assert_eq!(conditions[0].observed_generation, Some(3));
        let listeners = status.listeners.unwrap();
        assert_eq!(listeners[0].attached_routes, Some(0));
        let kinds = listeners[0].supported_kinds.as_ref().unwrap();
        assert_eq!(kinds[0].kind, "HTTPRoute");
        assert_eq!(kinds[0].group, None);
        let unresolved = &listeners[0].conditions.as_ref().unwrap()[0];
        assert_eq!(unresolved.condition_type, "ResolvedRefs");
        assert_eq!(unresolved.status, ConditionStatus::False);
        assert_eq!(listeners[1].attached_routes, None);
        assert_eq!(listeners[1].conditions, Some(Vec::new()));
    }

    #[tokio::test]
    async fn preserves_declared_parents_separately_from_controller_reports() {
        let route = descriptor("HTTPRoute", "httproutes", "v1beta1");
        let mut manifest = object(&route);
        manifest["spec"] = json!({"parentRefs": [
            {"name": "unreported"},
            {"group": "", "kind": "Service", "name": "mesh", "namespace": "another", "port": 8080}
        ]});
        let client = fixture(ROUTE, Some((StatusCode::OK, manifest.clone())));
        let summary = describe(&client, &route, &selection()).await.unwrap();
        let GatewayApiDetails::HttpRoute(unreported) = summary.details else {
            panic!("expected HTTPRoute summary");
        };
        assert_eq!(unreported.parent_refs.unwrap().len(), 2);
        assert_eq!(unreported.parents, None);
        manifest["status"] = json!({"parents": [{
            "parentRef": {"group": "", "kind": "Service", "name": "mesh", "namespace": "another",
                          "sectionName": "http", "port": 8080},
            "controllerName": "example.invalid/mesh",
            "conditions": [
                {"type": "Accepted", "status": "True"},
                {"type": "ResolvedRefs", "status": "False", "reason": "BackendNotFound"}
            ]
        }]});
        let client = fixture(ROUTE, Some((StatusCode::OK, manifest)));
        let summary = describe(&client, &route, &selection()).await.unwrap();
        assert_eq!(summary.api_version, route.api.api_version);
        let GatewayApiDetails::HttpRoute(route) = summary.details else {
            panic!("expected HTTPRoute summary");
        };
        let refs = route.parent_refs.unwrap();
        assert_eq!(refs[0].name, "unreported");
        assert_eq!(
            (
                refs[0].group.as_deref(),
                refs[0].kind.as_deref(),
                refs[0].namespace.as_deref()
            ),
            (None, None, None)
        );
        assert_eq!(refs[1].group.as_deref(), Some(""));
        let statuses = route.parents.unwrap();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].parent_ref.namespace.as_deref(), Some("another"));
        assert_eq!(statuses[0].parent_ref.section_name.as_deref(), Some("http"));
        assert_eq!(statuses[0].parent_ref.port, Some(8080));
        assert_eq!(statuses[0].controller_name, "example.invalid/mesh");
        let conditions = statuses[0].conditions.as_ref().unwrap();
        assert_eq!(conditions[0].status, ConditionStatus::True);
        assert_eq!(conditions[1].reason.as_deref(), Some("BackendNotFound"));
    }

    #[tokio::test]
    async fn uses_each_served_route_path_and_projects_parent_reports() {
        for (kind, plural, version, path) in [
            (
                "GRPCRoute",
                "grpcroutes",
                "v1",
                "/apis/gateway.networking.k8s.io/v1/namespaces/team/grpcroutes/edge",
            ),
            (
                "TCPRoute",
                "tcproutes",
                "v1alpha2",
                "/apis/gateway.networking.k8s.io/v1alpha2/namespaces/team/tcproutes/edge",
            ),
            (
                "TLSRoute",
                "tlsroutes",
                "v1",
                "/apis/gateway.networking.k8s.io/v1/namespaces/team/tlsroutes/edge",
            ),
            (
                "UDPRoute",
                "udproutes",
                "v1alpha2",
                "/apis/gateway.networking.k8s.io/v1alpha2/namespaces/team/udproutes/edge",
            ),
        ] {
            let resource = descriptor(kind, plural, version);
            let mut manifest = object(&resource);
            manifest["spec"] = json!({
                "parentRefs": [{"name": "edge-gateway", "sectionName": "listener", "port": 443}]
            });
            manifest["status"] = json!({"parents": [{
                "parentRef": {"name": "edge-gateway", "namespace": "infra"},
                "controllerName": "example.invalid/controller",
                "conditions": [{"type": "Accepted", "status": "Unknown", "reason": "Pending"}]
            }]});
            let client = fixture(path, Some((StatusCode::OK, manifest)));
            let summary = describe(&client, &resource, &selection()).await.unwrap();
            assert_eq!(summary.object, selection());
            assert_eq!(summary.api_version, resource.api.api_version);
            assert_eq!(summary.details.kind(), kind);
            let (GatewayApiDetails::GrpcRoute(route)
            | GatewayApiDetails::TcpRoute(route)
            | GatewayApiDetails::TlsRoute(route)
            | GatewayApiDetails::UdpRoute(route)) = summary.details
            else {
                panic!("expected route summary");
            };
            let declared = route.parent_refs.unwrap();
            assert_eq!(declared[0].name, "edge-gateway");
            assert_eq!(declared[0].section_name.as_deref(), Some("listener"));
            assert_eq!(declared[0].port, Some(443));
            let reported = route.parents.unwrap();
            assert_eq!(reported[0].parent_ref.namespace.as_deref(), Some("infra"));
            assert_eq!(reported[0].controller_name, "example.invalid/controller");
            assert_eq!(
                reported[0].conditions.as_ref().unwrap()[0].status,
                ConditionStatus::Unknown
            );
        }
    }

    #[tokio::test]
    async fn rejects_inexact_route_descriptors_and_responses() {
        const PATH: &str = "/apis/gateway.networking.k8s.io/v1/namespaces/team/grpcroutes/edge";
        let resource = descriptor("GRPCRoute", "grpcroutes", "v1");
        for invalid in [
            DiscoveredResource {
                scope: Scope::Cluster,
                ..resource.clone()
            },
            descriptor("GRPCRoute", "tcproutes", "v1"),
            descriptor("GrpcRoute", "grpcroutes", "v1"),
            DiscoveredResource {
                api: ApiResource {
                    api_version: format!("{GROUP}/v1alpha2"),
                    ..resource.api.clone()
                },
                ..resource.clone()
            },
        ] {
            assert!(matches!(
                describe(&fixture(PATH, None), &invalid, &selection()).await,
                Err(GatewayApiError::UnsupportedResource)
            ));
        }

        for (field, replacement) in [
            ("name", "another"),
            ("namespace", "other"),
            ("uid", "replaced"),
        ] {
            let mut manifest = object(&resource);
            manifest["metadata"][field] = json!(replacement);
            let client = fixture(PATH, Some((StatusCode::OK, manifest)));
            assert!(matches!(
                describe(&client, &resource, &selection()).await,
                Err(GatewayApiError::Read(GenericResourceError::InvalidResponse))
            ));
        }
        let client = fixture(
            PATH,
            Some((
                StatusCode::OK,
                object(&descriptor("TCPRoute", "tcproutes", "v1")),
            )),
        );
        assert!(matches!(
            describe(&client, &resource, &selection()).await,
            Err(GatewayApiError::Read(GenericResourceError::InvalidResponse))
        ));
    }

    #[tokio::test]
    async fn projects_only_class_controller_and_reported_acceptance_at_cluster_scope() {
        const PATH: &str = "/apis/gateway.networking.k8s.io/v1/gatewayclasses/edge";
        let mut class = descriptor("GatewayClass", "gatewayclasses", "v1");
        class.scope = Scope::Cluster;
        let selected = GenericObjectSummary {
            namespace: None,
            ..selection()
        };
        let mut manifest = object(&class);
        manifest["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("namespace");
        manifest["spec"] = json!({
            "controllerName": "example.invalid/controller",
            "parametersRef": {"name": "private-parameters", "kind": "Secret"}
        });
        for status in [None, Some(ConditionStatus::Unknown)] {
            if status.is_some() {
                manifest["status"] = json!({"conditions": [
                    {"type": "SupportedVersion", "status": "True"},
                    {"type": "Accepted", "status": "Unknown", "reason": "Pending", "message": "private-message"}
                ]});
            }
            let client = fixture(PATH, Some((StatusCode::OK, manifest.clone())));
            let summary = describe(&client, &class, &selected).await.unwrap();
            assert_eq!(summary.object, selected);
            assert!(!format!("{summary:?}").contains("private-"));
            let GatewayApiDetails::GatewayClass(details) = summary.details else {
                panic!("expected GatewayClass summary");
            };
            assert_eq!(
                details.controller_name.as_deref(),
                Some("example.invalid/controller")
            );
            assert_eq!(details.accepted.map(|condition| condition.status), status);
        }
        assert!(matches!(
            describe(&fixture(PATH, None), &class, &selection()).await,
            Err(GatewayApiError::Read(
                GenericResourceError::InvalidSelection
            ))
        ));
    }

    #[tokio::test]
    async fn projects_grant_metadata_without_following_targets() {
        const PATH: &str =
            "/apis/gateway.networking.k8s.io/v1beta1/namespaces/team/referencegrants/edge";
        let grant = descriptor("ReferenceGrant", "referencegrants", "v1beta1");
        let mut manifest = object(&grant);
        manifest["spec"] = json!({
            "from": [{"group": GROUP, "kind": "Gateway", "namespace": "other"}],
            "to": [{"group": "", "kind": "Secret", "name": "gateway-cert"}, {"group": "", "kind": "Service"}]
        });
        let client = fixture(PATH, Some((StatusCode::OK, manifest)));
        let summary = describe(&client, &grant, &selection()).await.unwrap();
        assert_eq!(summary.object.namespace.as_deref(), Some("team"));
        let GatewayApiDetails::ReferenceGrant(details) = summary.details else {
            panic!("expected ReferenceGrant summary");
        };
        let from = details.from.unwrap();
        assert_eq!(
            from[0],
            GrantSource {
                group: GROUP.into(),
                kind: "Gateway".into(),
                namespace: "other".into(),
            }
        );
        let to = details.to.unwrap();
        assert_eq!(
            to[0],
            GrantTarget {
                group: String::new(),
                kind: "Secret".into(),
                name: Some("gateway-cert".into()),
            }
        );
        assert_eq!(to[1].name, None);
    }

    #[tokio::test]
    async fn projects_backend_tls_targets_and_ancestor_conditions_without_tls_data() {
        for (version, path, spec) in [
            (
                "v1",
                "/apis/gateway.networking.k8s.io/v1/namespaces/team/backendtlspolicies/edge",
                json!({"targetRefs": [{"group": "", "kind": "Service", "name": "backend", "sectionName": "https"}],
                       "validation": {"caCertificateRefs": [{"name": "private-cert"}], "hostname": "private-host"}}),
            ),
            (
                "v1alpha2",
                "/apis/gateway.networking.k8s.io/v1alpha2/namespaces/team/backendtlspolicies/edge",
                json!({"targetRef": {"group": "", "kind": "Service", "name": "backend"},
                       "tls": {"caCertRefs": [{"name": "private-cert"}], "hostname": "private-host"}}),
            ),
        ] {
            let policy = descriptor("BackendTLSPolicy", "backendtlspolicies", version);
            let mut manifest = object(&policy);
            manifest["spec"] = spec;
            manifest["status"] = json!({"ancestors": [{
                "ancestorRef": {"name": "edge-gateway", "namespace": "other"},
                "controllerName": "example.invalid/controller",
                "conditions": [{"type": "Accepted", "status": "False", "reason": "Conflicted", "message": "private-message"}]
            }]});
            let client = fixture(path, Some((StatusCode::OK, manifest)));
            let summary = describe(&client, &policy, &selection()).await.unwrap();
            assert_eq!(summary.api_version, policy.api.api_version);
            assert!(!format!("{summary:?}").contains("private-"));
            let GatewayApiDetails::BackendTlsPolicy(details) = summary.details else {
                panic!("expected BackendTLSPolicy summary");
            };
            let targets = details.target_refs.unwrap();
            assert_eq!(targets[0].name, "backend");
            assert_eq!(
                targets[0].section_name.as_deref(),
                (version == "v1").then_some("https")
            );
            let ancestors = details.ancestors.unwrap();
            assert_eq!(
                ancestors[0].ancestor_ref.namespace.as_deref(),
                Some("other")
            );
            assert_eq!(
                ancestors[0].conditions.as_ref().unwrap()[0].status,
                ConditionStatus::False
            );
        }
    }

    #[tokio::test]
    async fn rejects_unavailable_apis_and_invalid_selections_or_responses() {
        let gateway = descriptor("Gateway", "gateways", "v1");
        let selected = selection();
        for (status, error) in [
            (StatusCode::NOT_FOUND, GenericResourceError::NotFound),
            (
                StatusCode::FORBIDDEN,
                GenericResourceError::Forbidden(verbs::GET),
            ),
            (
                StatusCode::PARTIAL_CONTENT,
                GenericResourceError::InvalidResponse,
            ),
        ] {
            let client = fixture(GATEWAY, Some((status, object(&gateway))));
            let actual = describe(&client, &gateway, &selected).await.unwrap_err();
            assert_eq!(actual.to_string(), error.to_string());
        }

        let mut unsupported = gateway.clone();
        unsupported.api.plural = "httproutes".into();
        assert!(matches!(
            describe(&fixture(GATEWAY, None), &unsupported, &selected).await,
            Err(GatewayApiError::UnsupportedResource)
        ));
        let mut no_get = gateway.clone();
        no_get.read_verbs.clear();
        assert!(matches!(
            describe(&fixture(GATEWAY, None), &no_get, &selected).await,
            Err(GatewayApiError::Read(
                GenericResourceError::UnsupportedVerb(verbs::GET)
            ))
        ));
        let mut invalid_version = gateway.clone();
        invalid_version.api.version = "v1/other".into();
        invalid_version.api.api_version = format!("{GROUP}/v1/other");
        assert!(matches!(
            describe(&fixture(GATEWAY, None), &invalid_version, &selected).await,
            Err(GatewayApiError::Read(
                GenericResourceError::InvalidDescriptor
            ))
        ));
        for invalid in [
            GenericObjectSummary {
                namespace: Some("other".into()),
                ..selected.clone()
            },
            GenericObjectSummary {
                uid: None,
                ..selected.clone()
            },
        ] {
            assert!(matches!(
                describe(&fixture(GATEWAY, None), &gateway, &invalid).await,
                Err(GatewayApiError::Read(
                    GenericResourceError::InvalidSelection
                ))
            ));
        }

        let mut replaced = object(&gateway);
        replaced["metadata"]["uid"] = json!("new-uid");
        let mut other_namespace = object(&gateway);
        other_namespace["metadata"]["namespace"] = json!("other");
        let mut other_version = object(&gateway);
        other_version["apiVersion"] = json!(format!("{GROUP}/v1beta1"));
        for mismatched in [replaced, other_namespace, other_version] {
            let client = fixture(GATEWAY, Some((StatusCode::OK, mismatched)));
            assert!(matches!(
                describe(&client, &gateway, &selected).await,
                Err(GatewayApiError::Read(GenericResourceError::InvalidResponse))
            ));
        }
        for invalid in [
            json!({"conditions": [{"type": "Accepted", "status": true}]}),
            json!([[], []]),
        ] {
            let mut malformed = object(&gateway);
            malformed["status"] = invalid;
            let client = fixture(GATEWAY, Some((StatusCode::OK, malformed)));
            assert!(matches!(
                describe(&client, &gateway, &selected).await,
                Err(GatewayApiError::InvalidSummary)
            ));
        }
    }
}
