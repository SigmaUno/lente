use std::{fmt, time::Duration};

use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::{
    ListableResource,
    api::{
        apps::v1::Deployment,
        core::v1::{Event, Namespace, Service},
    },
    jiff::Timestamp,
    serde::de::DeserializeOwned,
};
use kube::{
    Client, Config,
    api::{ListParams, ObjectList, Request, Resource},
};
use thiserror::Error;

use crate::kubeconfig::has_credential_command;

const MAX_ITEMS: u32 = 500;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentSummary {
    pub name: String,
    pub namespace: String,
    pub desired_replicas: i32,
    pub ready_replicas: i32,
    pub available_replicas: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSummary {
    pub name: String,
    pub namespace: String,
    pub service_type: String,
    pub cluster_ip: Option<String>,
    pub external_name: Option<String>,
    pub ports: Vec<ServicePortSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePortSummary {
    pub port: i32,
    pub protocol: String,
    pub node_port: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceSummary {
    pub name: String,
    pub phase: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct EventSummary {
    pub name: String,
    pub namespace: String,
    pub reason: String,
    pub event_type: String,
    pub object_name: String,
    pub object_kind: String,
    pub message: String,
    pub time: String,
}

impl fmt::Debug for EventSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSummary").finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum ResourceListError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("The configured proxy is unsupported. Check the proxy settings for this context.")]
    UnsupportedProxy,
    #[error("Could not configure the Kubernetes client. Check the server URL and TLS settings.")]
    ClientSetup,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("The request to list {0} timed out. Check cluster connectivity and retry.")]
    Timeout(&'static str),
    #[error("Could not reach the Kubernetes API. Check cluster connectivity and TLS settings.")]
    Connection,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to list {resource} {scope}."
    )]
    Forbidden {
        resource: &'static str,
        scope: &'static str,
    },
    #[error("The Kubernetes API could not find the {resource} endpoint. {help}")]
    NotFound {
        resource: &'static str,
        help: &'static str,
    },
    #[error("The Kubernetes API is rate limiting requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Kubernetes API returned HTTP {status} while listing {resource}.")]
    Api { resource: &'static str, status: u16 },
    #[error("The Kubernetes API returned an invalid {0} list. Check the server URL.")]
    InvalidResponse(&'static str),
    #[error("The {0} list exceeded the browser's size limit.")]
    SnapshotTooLarge(&'static str),
}

pub async fn list_deployments(config: Config) -> Result<Vec<DeploymentSummary>, ResourceListError> {
    deployments(&client(config)?).await
}

pub async fn list_services(config: Config) -> Result<Vec<ServiceSummary>, ResourceListError> {
    services(&client(config)?).await
}

pub async fn list_namespaces(config: Config) -> Result<Vec<NamespaceSummary>, ResourceListError> {
    namespaces(&client(config)?).await
}

pub async fn list_events(config: Config) -> Result<Vec<EventSummary>, ResourceListError> {
    events(&client(config)?).await
}

fn client(mut config: Config) -> Result<Client, ResourceListError> {
    if has_credential_command(&config.auth_info) {
        return Err(ResourceListError::CredentialCommandRequiresApproval);
    }
    config.default_retry = false;
    Client::try_from(config).map_err(|err| match err {
        kube::Error::Auth(_) => ResourceListError::Credentials,
        kube::Error::ProxyProtocolUnsupported { .. }
        | kube::Error::ProxyProtocolDisabled { .. } => ResourceListError::UnsupportedProxy,
        _ => ResourceListError::ClientSetup,
    })
}

async fn deployments(client: &Client) -> Result<Vec<DeploymentSummary>, ResourceListError> {
    let items = list::<Deployment>(client, Some(client.default_namespace())).await?;
    Ok(items
        .into_iter()
        .map(|item| {
            let status = item.status.unwrap_or_default();
            DeploymentSummary {
                name: item.metadata.name.unwrap_or_default(),
                namespace: item.metadata.namespace.unwrap_or_default(),
                desired_replicas: item.spec.and_then(|spec| spec.replicas).unwrap_or(1),
                ready_replicas: status.ready_replicas.unwrap_or_default(),
                available_replicas: status.available_replicas.unwrap_or_default(),
            }
        })
        .collect())
}

async fn services(client: &Client) -> Result<Vec<ServiceSummary>, ResourceListError> {
    let items = list::<Service>(client, Some(client.default_namespace())).await?;
    Ok(items
        .into_iter()
        .map(|item| {
            let spec = item.spec.unwrap_or_default();
            ServiceSummary {
                name: item.metadata.name.unwrap_or_default(),
                namespace: item.metadata.namespace.unwrap_or_default(),
                service_type: spec.type_.unwrap_or_else(|| "ClusterIP".into()),
                cluster_ip: spec.cluster_ip.filter(|ip| !ip.is_empty()),
                external_name: spec.external_name,
                ports: spec
                    .ports
                    .unwrap_or_default()
                    .into_iter()
                    .map(|port| ServicePortSummary {
                        port: port.port,
                        protocol: port.protocol.unwrap_or_else(|| "TCP".into()),
                        node_port: port.node_port,
                    })
                    .collect(),
            }
        })
        .collect())
}

async fn namespaces(client: &Client) -> Result<Vec<NamespaceSummary>, ResourceListError> {
    let items = list::<Namespace>(client, None).await?;
    Ok(items
        .into_iter()
        .map(|item| NamespaceSummary {
            name: item.metadata.name.unwrap_or_default(),
            phase: item
                .status
                .and_then(|status| status.phase)
                .unwrap_or_else(|| "Unknown".into()),
        })
        .collect())
}

async fn events(client: &Client) -> Result<Vec<EventSummary>, ResourceListError> {
    let items = list::<Event>(client, Some(client.default_namespace())).await?;
    let mut events: Vec<_> = items
        .into_iter()
        .map(|item| {
            let time = event_time(&item);
            let summary = EventSummary {
                name: item.metadata.name.unwrap_or_default(),
                namespace: item.metadata.namespace.unwrap_or_default(),
                reason: item.reason.unwrap_or_default(),
                event_type: item.type_.unwrap_or_default(),
                object_name: item.involved_object.name.unwrap_or_default(),
                object_kind: item.involved_object.kind.unwrap_or_default(),
                message: item.message.unwrap_or_default(),
                time: time.map(|time| time.to_string()).unwrap_or_default(),
            };
            (time, summary)
        })
        .collect();
    events.sort_by(|(left_time, left), (right_time, right)| {
        right_time
            .cmp(left_time)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(events.into_iter().map(|(_, summary)| summary).collect())
}

pub(crate) fn event_time(event: &Event) -> Option<Timestamp> {
    event
        .series
        .as_ref()
        .and_then(|series| series.last_observed_time.as_ref().map(|time| time.0))
        .or(event.last_timestamp.as_ref().map(|time| time.0))
        .or(event.event_time.as_ref().map(|time| time.0))
        .or(event.first_timestamp.as_ref().map(|time| time.0))
        .or(event
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|time| time.0))
}

async fn list<K>(client: &Client, namespace: Option<&str>) -> Result<Vec<K>, ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    let resource = K::URL_PATH_SEGMENT;
    if namespace.is_some_and(|ns| {
        ns.is_empty()
            || ns.len() > 63
            || ns.starts_with('-')
            || ns.ends_with('-')
            || !ns
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    }) {
        return Err(ResourceListError::InvalidNamespace);
    }
    let request = Request::new(K::url_path(&(), namespace))
        .list(&ListParams::default().limit(MAX_ITEMS))
        .map_err(|_| ResourceListError::ClientSetup)?;
    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .send(request.map(Into::into))
            .await
            .map_err(|err| match err {
                kube::Error::Auth(_) => ResourceListError::Credentials,
                _ => ResourceListError::Connection,
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 => ResourceListError::Unauthorized,
                403 => ResourceListError::Forbidden {
                    resource,
                    scope: if namespace.is_some() { "in the selected namespace" } else { "at cluster scope" },
                },
                404 => ResourceListError::NotFound {
                    resource,
                    help: if namespace.is_some() {
                        "Check that the selected namespace exists and that the cluster serves this API."
                    } else {
                        "Check the selected cluster's server URL."
                    },
                },
                429 => ResourceListError::RateLimited,
                status => ResourceListError::Api { resource, status },
            });
        }
        Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map(|body| body.to_bytes())
            .map_err(|err| {
                if err.is::<LengthLimitError>() {
                    ResourceListError::SnapshotTooLarge(resource)
                } else {
                    ResourceListError::Connection
                }
            })
    })
    .await
    .map_err(|_| ResourceListError::Timeout(resource))??;

    let mut snapshot: ObjectList<K> =
        serde_json::from_slice(&bytes).map_err(|_| ResourceListError::InvalidResponse(resource))?;
    if snapshot.types.kind != K::LIST_KIND || snapshot.types.api_version != K::API_VERSION {
        return Err(ResourceListError::InvalidResponse(resource));
    }
    // simplify: Require one complete page; use bounded continuation requests for larger lists.
    if snapshot.items.len() > MAX_ITEMS as usize
        || snapshot
            .metadata
            .continue_
            .is_some_and(|token| !token.is_empty())
    {
        return Err(ResourceListError::SnapshotTooLarge(resource));
    }
    if snapshot.items.iter().any(|item| {
        let meta = item.meta();
        meta.name
            .as_deref()
            .is_none_or(|name| name.trim().is_empty() || name.chars().any(char::is_control))
            || meta.namespace.as_deref().filter(|ns| !ns.is_empty()) != namespace
    }) {
        return Err(ResourceListError::InvalidResponse(resource));
    }
    snapshot
        .items
        .sort_unstable_by(|left, right| left.meta().name.cmp(&right.meta().name));
    Ok(snapshot.items)
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const DEPLOYMENTS: &str = "/apis/apps/v1/namespaces/team/deployments";
    const SERVICES: &str = "/api/v1/namespaces/team/services";
    const NAMESPACES: &str = "/api/v1/namespaces";
    const EVENTS: &str = "/api/v1/namespaces/team/events";

    fn fixture(namespace: &str, path: &'static str, status: StatusCode, body: Vec<u8>) -> Client {
        let mut response = Some(
            Response::builder()
                .status(status)
                .body(Body::from(body))
                .unwrap(),
        );
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), Some("&limit=500"));
                future::ready(Ok::<_, Infallible>(
                    response.take().expect("unexpected request"),
                ))
            }),
            namespace,
        )
    }

    #[tokio::test]
    async fn lists_namespace_events_newest_first_with_name_tiebreaks() {
        let client = fixture(
            "team",
            EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","items":[
                {"metadata":{"name":"no-time","namespace":"team"},"involvedObject":{}},
                {"metadata":{"name":"b-tie","namespace":"team"},"involvedObject":{},
                 "lastTimestamp":"2026-11-30T09:02:00Z"},
                {"metadata":{"name":"z-newest","namespace":"team"},
                 "involvedObject":{"name":"node-a","kind":"Node"},
                 "reason":"NodeNotReady","type":"Warning","message":"Node is not ready",
                 "lastTimestamp":"2026-11-30T09:00:00Z",
                 "series":{"count":2,"lastObservedTime":"2026-11-30T09:02:00.000001Z"}},
                {"metadata":{"name":"earliest","namespace":"team","creationTimestamp":"2026-11-30T09:01:00Z"},
                 "involvedObject":{}},
                {"metadata":{"name":"a-tie","namespace":"team"},"involvedObject":{},
                 "eventTime":"2026-11-30T10:02:00+01:00"}
            ]}"#.to_vec(),
        );
        let result = events(&client).await.unwrap();
        let timeline: Vec<_> = result
            .iter()
            .map(|item| (item.name.as_str(), item.time.as_str()))
            .collect();
        assert_eq!(
            timeline,
            [
                ("z-newest", "2026-11-30T09:02:00.000001Z"),
                ("a-tie", "2026-11-30T09:02:00Z"),
                ("b-tie", "2026-11-30T09:02:00Z"),
                ("earliest", "2026-11-30T09:01:00Z"),
                ("no-time", ""),
            ]
        );
        assert_eq!(
            result[0],
            EventSummary {
                name: "z-newest".into(),
                namespace: "team".into(),
                reason: "NodeNotReady".into(),
                event_type: "Warning".into(),
                object_name: "node-a".into(),
                object_kind: "Node".into(),
                message: "Node is not ready".into(),
                time: "2026-11-30T09:02:00.000001Z".into(),
            }
        );

        let client = fixture(
            "team",
            EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","items":[
                {"metadata":{"name":"out-of-scope","namespace":"other"},"involvedObject":{"namespace":"team"}}
            ]}"#.to_vec(),
        );
        assert!(matches!(
            events(&client).await,
            Err(ResourceListError::InvalidResponse("events"))
        ));
    }

    #[tokio::test]
    async fn summarizes_typed_resources_using_their_correct_scopes() {
        let client = fixture(
            "team",
            DEPLOYMENTS,
            StatusCode::OK,
            json!({
                "apiVersion": "apps/v1", "kind": "DeploymentList", "items": [
                    {"metadata": {"name": "web", "namespace": "team"},
                     "spec": {"replicas": 3, "selector": {}, "template": {}},
                     "status": {"readyReplicas": 2, "availableReplicas": 1}},
                    {"metadata": {"name": "api", "namespace": "team"},
                     "spec": {"replicas": 0, "selector": {}, "template": {}}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = deployments(&client).await.unwrap();
        assert_eq!(
            result
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["api", "web"]
        );
        assert_eq!(result[0].desired_replicas, 0);
        assert_eq!(
            result[1],
            DeploymentSummary {
                name: "web".into(),
                namespace: "team".into(),
                desired_replicas: 3,
                ready_replicas: 2,
                available_replicas: 1,
            }
        );

        let client = fixture(
            "team",
            SERVICES,
            StatusCode::OK,
            json!({
                "apiVersion": "v1", "kind": "ServiceList", "items": [
                    {"metadata": {"name": "db", "namespace": "team"},
                     "spec": {"clusterIP": "None", "ports": [{"port": 5432}]}},
                    {"metadata": {"name": "remote", "namespace": "team"},
                     "spec": {"type": "ExternalName", "externalName": "remote.example"}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = services(&client).await.unwrap();
        assert_eq!(
            result[0],
            ServiceSummary {
                name: "db".into(),
                namespace: "team".into(),
                service_type: "ClusterIP".into(),
                cluster_ip: Some("None".into()),
                external_name: None,
                ports: vec![ServicePortSummary {
                    port: 5432,
                    protocol: "TCP".into(),
                    node_port: None
                }],
            }
        );
        assert_eq!(result[1].service_type, "ExternalName");
        assert_eq!(result[1].external_name.as_deref(), Some("remote.example"));

        let client = fixture(
            "ignored/namespace",
            NAMESPACES,
            StatusCode::OK,
            json!({
                "apiVersion": "v1", "kind": "NamespaceList", "items": [
                    {"metadata": {"name": "team"}, "status": {"phase": "Terminating"}},
                    {"metadata": {"name": "default"}, "status": {"phase": "Active"}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = namespaces(&client).await.unwrap();
        assert_eq!(
            result,
            [
                NamespaceSummary {
                    name: "default".into(),
                    phase: "Active".into()
                },
                NamespaceSummary {
                    name: "team".into(),
                    phase: "Terminating".into()
                },
            ]
        );
        assert!(matches!(
            services(&client).await,
            Err(ResourceListError::InvalidNamespace)
        ));
    }

    #[tokio::test]
    async fn distinguishes_denied_absent_and_empty_lists() {
        let private = b"synthetic-secret".to_vec();
        let client = fixture("team", NAMESPACES, StatusCode::FORBIDDEN, private.clone());
        let err = namespaces(&client).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceListError::Forbidden {
                resource: "namespaces",
                ..
            }
        ));
        assert!(
            err.to_string()
                .contains("permission to list namespaces at cluster scope")
        );
        assert!(!format!("{err:?} {err}").contains("synthetic-secret"));

        let client = fixture("team", SERVICES, StatusCode::NOT_FOUND, private);
        let err = services(&client).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceListError::NotFound {
                resource: "services",
                ..
            }
        ));
        assert!(err.to_string().contains("selected namespace exists"));
        assert!(!format!("{err:?} {err}").contains("synthetic-secret"));

        let client = fixture(
            "team",
            SERVICES,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[]}"#.to_vec(),
        );
        assert!(services(&client).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_incomplete_oversized_and_mismatched_lists() {
        let item = json!({"metadata": {"name": "app", "namespace": "team"}});
        for body in [
            vec![b' '; MAX_RESPONSE_BYTES + 1],
            json!({"apiVersion": "v1", "kind": "ServiceList", "metadata": {"continue": "opaque"}, "items": []}).to_string().into_bytes(),
            json!({"apiVersion": "v1", "kind": "ServiceList", "items": vec![item; MAX_ITEMS as usize + 1]}).to_string().into_bytes(),
        ] {
            let client = fixture("team", SERVICES, StatusCode::OK, body);
            assert!(matches!(services(&client).await, Err(ResourceListError::SnapshotTooLarge("services"))));
        }
        for body in [
            br#"{"apiVersion":"v1","kind":"PodList","items":[]}"#.as_slice(),
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[{"metadata":{"name":"app","namespace":"other"}}]}"#,
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[{"metadata":{"namespace":"team"}}]}"#,
        ] {
            let client = fixture("team", SERVICES, StatusCode::OK, body.to_vec());
            assert!(matches!(services(&client).await, Err(ResourceListError::InvalidResponse("services"))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_stalled_requests() {
        let client = Client::new(
            service_fn(|_: Request<Body>| future::pending::<Result<Response<Body>, Infallible>>()),
            "team",
        );
        assert!(matches!(
            deployments(&client).await,
            Err(ResourceListError::Timeout("deployments"))
        ));
    }
}
