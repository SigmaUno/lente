use std::collections::{BTreeMap, HashSet};

use http::StatusCode;
use k8s_openapi::{
    api::core::v1::{Node, Pod, PodSpec, ResourceRequirements},
    apimachinery::pkg::{api::resource::Quantity, apis::meta::v1::ObjectMeta},
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, ListParams, Request, Resource},
};
use thiserror::Error;

use crate::{
    resource_metrics::{scaled_quantity, scaled_quantity_wide},
    resources::{
        ResourceListError, bounded_list, client, dns_subdomain, request_json_with_status,
        valid_resource_uid, validate_namespace,
    },
};

const NANO: i32 = 9;
const NANOS_PER_UNIT: u128 = 1_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeResourceRequests {
    pub name: String,
    pub uid: String,
    pub allocatable: NodeAllocatable,
    pub scheduled_requests: Result<ScheduledPodRequests, NodePodRequestsError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeAllocatable {
    pub cpu_nanocores: Option<u64>,
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledPodRequests {
    pub pods: usize,
    pub cpu_nanocores: u64,
    pub memory_bytes: u64,
}

#[derive(Debug, Error)]
pub enum NodeResourceRequestsError {
    #[error("Select a Node with a valid name and UID.")]
    InvalidSelection,
    #[error(
        "Permission denied. The selected credentials need permission to get nodes at cluster scope."
    )]
    Forbidden,
    #[error("The selected Node was not found. Refresh the Node inventory.")]
    NotFound,
    #[error("The selected Node was replaced. Refresh the Node inventory.")]
    Replaced,
    #[error("The Kubernetes API returned invalid Node data for the selected Node.")]
    InvalidResponse,
    #[error("The selected Node reported an invalid allocatable quantity.")]
    InvalidAllocatable,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum NodePodRequestsError {
    #[error(
        "Permission denied. The selected credentials need permission to list pods at cluster scope."
    )]
    Forbidden,
    #[error("The scheduled Pod list was incomplete or exceeded its limit.")]
    Incomplete,
    #[error("The Kubernetes API returned invalid scheduled Pod data for the selected Node.")]
    InvalidResponse,
    #[error("A scheduled Pod request or the total could not be represented.")]
    InvalidQuantity,
    #[error("The scheduled Pod list was unavailable.")]
    Unavailable,
}

pub async fn node_resource_requests(
    config: Config,
    name: &str,
    uid: &str,
) -> Result<NodeResourceRequests, NodeResourceRequestsError> {
    read(&client(config)?, name, uid).await
}

pub(crate) async fn read(
    client: &Client,
    name: &str,
    uid: &str,
) -> Result<NodeResourceRequests, NodeResourceRequestsError> {
    if !dns_subdomain(name) || !valid_resource_uid(uid) {
        return Err(NodeResourceRequestsError::InvalidSelection);
    }
    read_node(client, name, uid).await?;
    let scheduled_requests = scheduled_requests(client, name).await;
    let allocatable = read_node(client, name, uid).await?;
    Ok(NodeResourceRequests {
        name: name.into(),
        uid: uid.into(),
        allocatable,
        scheduled_requests,
    })
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct NodeResponse {
    api_version: String,
    kind: String,
    metadata: ObjectMeta,
    status: Option<NodeStatus>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct NodeStatus {
    allocatable: Option<BTreeMap<String, Quantity>>,
}

async fn read_node(
    client: &Client,
    name: &str,
    uid: &str,
) -> Result<NodeAllocatable, NodeResourceRequestsError> {
    let request = Request::new(Node::url_path(&(), None))
        .get(name, &GetParams::default())
        .map_err(|_| NodeResourceRequestsError::InvalidSelection)?;
    let (status, node): (_, NodeResponse) = request_json_with_status(client, request, "nodes")
        .await
        .map_err(|error| match error {
            ResourceListError::Api { status: 403, .. } => NodeResourceRequestsError::Forbidden,
            ResourceListError::Api { status: 404, .. } => NodeResourceRequestsError::NotFound,
            ResourceListError::InvalidResponse(_) => NodeResourceRequestsError::InvalidResponse,
            error => error.into(),
        })?;
    if status != StatusCode::OK
        || node.api_version != "v1"
        || node.kind != "Node"
        || node.metadata.name.as_deref() != Some(name)
        || node
            .metadata
            .namespace
            .as_deref()
            .is_some_and(|namespace| !namespace.is_empty())
    {
        return Err(NodeResourceRequestsError::InvalidResponse);
    }
    let returned_uid = node
        .metadata
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(NodeResourceRequestsError::InvalidResponse)?;
    if returned_uid != uid {
        return Err(NodeResourceRequestsError::Replaced);
    }
    let allocatable = node.status.and_then(|status| status.allocatable);
    let field = |key, decimals| {
        allocatable
            .as_ref()
            .and_then(|values| values.get(key))
            .map(|quantity| {
                scaled_quantity(&quantity.0, decimals)
                    .ok_or(NodeResourceRequestsError::InvalidAllocatable)
            })
            .transpose()
    };
    Ok(NodeAllocatable {
        cpu_nanocores: field("cpu", NANO)?,
        memory_bytes: field("memory", 0)?,
    })
}

async fn scheduled_requests(
    client: &Client,
    node: &str,
) -> Result<ScheduledPodRequests, NodePodRequestsError> {
    let params = ListParams::default().fields(&format!(
        "spec.nodeName={node},status.phase!=Succeeded,status.phase!=Failed"
    ));
    let pods = bounded_list::<Pod>(client, None, params)
        .await
        .map_err(|error| match error {
            ResourceListError::Forbidden { .. } => NodePodRequestsError::Forbidden,
            ResourceListError::SnapshotTooLarge(_) => NodePodRequestsError::Incomplete,
            ResourceListError::InvalidResponse(_) => NodePodRequestsError::InvalidResponse,
            _ => NodePodRequestsError::Unavailable,
        })?;
    let invalid = NodePodRequestsError::InvalidResponse;
    let quantity = NodePodRequestsError::InvalidQuantity;
    let mut names = HashSet::new();
    let mut uids = HashSet::new();
    let (mut count, mut cpu, mut memory) = (0, 0_u128, 0_u128);
    for pod in &pods {
        let spec = pod
            .spec
            .as_ref()
            .filter(|spec| spec.node_name.as_deref() == Some(node))
            .ok_or(invalid)?;
        let namespace = pod
            .metadata
            .namespace
            .as_deref()
            .filter(|namespace| validate_namespace(namespace).is_ok())
            .ok_or(invalid)?;
        let name = pod
            .metadata
            .name
            .as_deref()
            .filter(|name| dns_subdomain(name))
            .ok_or(invalid)?;
        let uid = pod
            .metadata
            .uid
            .as_deref()
            .filter(|uid| valid_resource_uid(uid))
            .ok_or(invalid)?;
        if !names.insert((namespace, name)) || !uids.insert(uid) {
            return Err(invalid);
        }
        if matches!(
            pod.status
                .as_ref()
                .and_then(|status| status.phase.as_deref()),
            Some("Succeeded" | "Failed")
        ) {
            continue;
        }
        if spec.containers.is_empty() {
            return Err(invalid);
        }
        count += 1;
        cpu = cpu
            .checked_add(pod_request(spec, "cpu").ok_or(quantity)?)
            .ok_or(quantity)?;
        memory = memory
            .checked_add(pod_request(spec, "memory").ok_or(quantity)?)
            .ok_or(quantity)?;
    }
    Ok(ScheduledPodRequests {
        pods: count,
        cpu_nanocores: u64::try_from(cpu).map_err(|_| quantity)?,
        memory_bytes: u64::try_from(memory.div_ceil(NANOS_PER_UNIT)).map_err(|_| quantity)?,
    })
}

fn pod_request(pod: &PodSpec, resource: &str) -> Option<u128> {
    let requested = |resources: Option<&ResourceRequirements>| {
        resources
            .and_then(|resources| resources.requests.as_ref())
            .and_then(|requests| requests.get(resource))
            .map_or(Some(0), |quantity| scaled_quantity_wide(&quantity.0, NANO))
    };

    let mut running = pod.containers.iter().try_fold(0_u128, |total, container| {
        total.checked_add(requested(container.resources.as_ref())?)
    })?;
    let (mut sidecars, mut init_peak) = (0_u128, 0_u128);
    for container in pod.init_containers.iter().flatten() {
        let request = requested(container.resources.as_ref())?;
        let during_init = sidecars.checked_add(request)?;
        if container.restart_policy.as_deref() == Some("Always") {
            sidecars = during_init;
        }
        init_peak = init_peak.max(during_init);
    }
    running = running.checked_add(sidecars)?;
    let request = match pod
        .resources
        .as_ref()
        .and_then(|resources| resources.requests.as_ref())
        .and_then(|requests| requests.get(resource))
    {
        Some(quantity) => scaled_quantity_wide(&quantity.0, NANO)?,
        None => running.max(init_peak),
    };
    let overhead = pod
        .overhead
        .as_ref()
        .and_then(|overhead| overhead.get(resource))
        .map_or(Some(0), |quantity| scaled_quantity_wide(&quantity.0, NANO))?;
    request.checked_add(overhead)
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Request, Response};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const NAME: &str = "worker";
    const UID: &str = "node-uid";
    const NODE: &str = "/api/v1/nodes/worker";
    const PODS: &str = "/api/v1/pods";
    const MIB: u64 = 1024 * 1024;

    type Step = (&'static str, StatusCode, Value);

    fn fixture(steps: impl IntoIterator<Item = Step>) -> Client {
        let mut steps: VecDeque<_> = steps.into_iter().collect();
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (path, status, body) = steps.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                if path == PODS {
                    let query = request.uri().query().expect("bounded Pod selector");
                    let params: HashSet<_> =
                        query.split('&').filter(|param| !param.is_empty()).collect();
                    assert_eq!(
                        params,
                        HashSet::from([
                            "limit=500",
                            "fieldSelector=spec.nodeName%3Dworker%2Cstatus.phase%21%3DSucceeded%2Cstatus.phase%21%3DFailed",
                        ])
                    );
                } else {
                    assert!(request.uri().query().is_none());
                }
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "ignored-namespace",
        )
    }

    fn node(uid: &str, allocatable: Value) -> Step {
        (
            NODE,
            StatusCode::OK,
            json!({"apiVersion":"v1","kind":"Node",
                "metadata":{"name":NAME,"uid":uid},
                "status":{"capacity":{"cpu":"99","memory":"99Gi"},"allocatable":allocatable}
            }),
        )
    }

    fn pod(name: &str, namespace: &str, uid: &str, phase: &str) -> Value {
        json!({"metadata":{"name":name,"namespace":namespace,"uid":uid},
            "spec":{"nodeName":NAME,"containers":[{"name":"app"}]},
            "status":{"phase":phase}})
    }

    fn list(items: Vec<Value>) -> Step {
        (
            PODS,
            StatusCode::OK,
            json!({"apiVersion":"v1","kind":"PodList","items":items}),
        )
    }

    #[tokio::test]
    async fn sums_effective_declared_requests_from_all_namespaces_and_ignores_terminal_pods() {
        let mut app = pod("same-name", "team", "pod-first", "Running");
        app["spec"]["containers"] = json!([
            {"name":"app","resources":{"requests":{"cpu":"200m","memory":"32Mi"},
                "limits":{"cpu":"8","memory":"8Gi"}}},
            {"name":"extra","resources":{"requests":{"cpu":"50m","memory":"64Mi"}}},
        ]);
        app["spec"]["initContainers"] = json!([
            {"name":"sidecar","restartPolicy":"Always","resources":{"requests":{"cpu":"100m","memory":"16Mi"}}},
            {"name":"init","resources":{"requests":{"cpu":"700m","memory":"8Mi"}}},
        ]);
        app["spec"]["resources"] = json!({"requests":{"memory":"128Mi"}});
        app["spec"]["overhead"] = json!({"cpu":"50m","memory":"16Mi"});
        let mut pending = pod("same-name", "other", "pod-second", "Pending");
        pending["spec"]["containers"][0]["resources"] =
            json!({"requests":{"cpu":"100m","memory":"64Mi"}});
        let mut done = pod("done", "team", "pod-terminal", "Succeeded");
        done["spec"]["containers"][0]["resources"] =
            json!({"requests":{"cpu":"99","memory":"99Gi"}});
        let client = fixture([
            node(UID, json!({"cpu":"1","memory":"1Gi"})),
            list(vec![app, pending, done]),
            node(UID, json!({"cpu":"3500m","memory":"1.5Gi"})),
        ]);
        let result = read(&client, NAME, UID).await.unwrap();
        assert_eq!((result.name.as_str(), result.uid.as_str()), (NAME, UID));
        assert_eq!(
            result.allocatable,
            NodeAllocatable {
                cpu_nanocores: Some(3_500_000_000),
                memory_bytes: Some(1536 * MIB),
            }
        );
        assert_eq!(
            result.scheduled_requests.unwrap(),
            ScheduledPodRequests {
                pods: 2,
                cpu_nanocores: 950_000_000,
                memory_bytes: 208 * MIB,
            }
        );
    }

    #[tokio::test]
    async fn distinguishes_unreported_allocatable_complete_zero_and_fractional_byte_requests() {
        let allocatable = json!({"memory":"0"});
        for (items, expected) in [
            (
                vec![],
                ScheduledPodRequests {
                    pods: 0,
                    cpu_nanocores: 0,
                    memory_bytes: 0,
                },
            ),
            (
                vec![pod("empty", "team", "empty-uid", "Running")],
                ScheduledPodRequests {
                    pods: 1,
                    cpu_nanocores: 0,
                    memory_bytes: 0,
                },
            ),
            (
                {
                    let mut fractional = pod("fractional", "team", "fractional-uid", "Running");
                    fractional["spec"]["containers"] = json!([
                        {"name":"app","resources":{"requests":{"memory":"500m"}}},
                        {"name":"extra","resources":{"requests":{"memory":"500m"}}},
                    ]);
                    vec![fractional]
                },
                ScheduledPodRequests {
                    pods: 1,
                    cpu_nanocores: 0,
                    memory_bytes: 1,
                },
            ),
        ] {
            let client = fixture([
                node(UID, allocatable.clone()),
                list(items),
                node(UID, allocatable.clone()),
            ]);
            let result = read(&client, NAME, UID).await.unwrap();
            assert_eq!(
                result.allocatable,
                NodeAllocatable {
                    cpu_nanocores: None,
                    memory_bytes: Some(0)
                }
            );
            assert_eq!(result.scheduled_requests, Ok(expected));
        }
    }

    #[tokio::test]
    async fn keeps_allocatable_with_denied_incomplete_or_invalid_pod_data() {
        let allocatable = json!({"cpu":"2"});
        let mut foreign = pod("foreign", "team", "foreign-uid", "Running");
        foreign["spec"]["nodeName"] = json!("another-node");
        let mut malformed = pod("malformed", "team", "malformed-uid", "Running");
        malformed["spec"]["containers"][0]["resources"] = json!({"requests":{"cpu":"-1m"}});
        let mut incomplete = list(vec![]);
        incomplete.2["metadata"] = json!({"remainingItemCount":1});
        let duplicate = pod("duplicate", "team", "same-uid", "Pending");
        for (step, expected) in [
            (
                (PODS, StatusCode::FORBIDDEN, json!({"message":"private"})),
                NodePodRequestsError::Forbidden,
            ),
            (incomplete, NodePodRequestsError::Incomplete),
            (list(vec![foreign]), NodePodRequestsError::InvalidResponse),
            (
                list(vec![duplicate.clone(), duplicate]),
                NodePodRequestsError::InvalidResponse,
            ),
            (list(vec![malformed]), NodePodRequestsError::InvalidQuantity),
        ] {
            let client = fixture([
                node(UID, allocatable.clone()),
                step,
                node(UID, allocatable.clone()),
            ]);
            let result = read(&client, NAME, UID).await.unwrap();
            assert_eq!(result.allocatable.cpu_nanocores, Some(2_000_000_000));
            assert_eq!(result.scheduled_requests, Err(expected));
        }
    }

    #[tokio::test]
    async fn validates_cluster_scoped_node_identity_before_and_after_the_pod_list() {
        let no_requests = fixture([]);
        assert!(matches!(
            read(&no_requests, "../nodes", UID).await,
            Err(NodeResourceRequestsError::InvalidSelection)
        ));
        let wrong_uid = fixture([node("replaced", json!({}))]);
        assert!(matches!(
            read(&wrong_uid, NAME, UID).await,
            Err(NodeResourceRequestsError::Replaced)
        ));
        let mut namespaced = node(UID, json!({}));
        namespaced.2["metadata"]["namespace"] = json!("team");
        assert!(matches!(
            read(&fixture([namespaced]), NAME, UID).await,
            Err(NodeResourceRequestsError::InvalidResponse)
        ));
        let bad_allocatable = fixture([node(UID, json!({"memory":"2MiB"}))]);
        assert!(matches!(
            read(&bad_allocatable, NAME, UID).await,
            Err(NodeResourceRequestsError::InvalidAllocatable)
        ));
        let replaced = fixture([
            node(UID, json!({})),
            list(vec![]),
            node("replaced", json!({})),
        ]);
        assert!(matches!(
            read(&replaced, NAME, UID).await,
            Err(NodeResourceRequestsError::Replaced)
        ));
    }
}
