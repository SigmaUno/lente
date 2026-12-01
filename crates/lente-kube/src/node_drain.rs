use http::StatusCode;
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::{
    Client, Config,
    api::{GetParams, ListParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    pod_eviction::{PodProtection, pod_protections},
    resources::{
        ResourceListError, bounded_list, client, dns_subdomain, request_json_with_status,
        valid_resource_uid, validate_namespace,
    },
};

mod eviction;
pub use eviction::{DrainOutcome, DrainReview, DrainStop, NodeDrainer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainPreview {
    pub node_name: String,
    pub node_uid: String,
    pub unschedulable: bool,
    pub eligible: Vec<DrainPod>,
    pub blocked: Vec<BlockedDrainPod>,
    pub pdb_notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DrainPod {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedDrainPod {
    pub pod: DrainPod,
    pub reasons: Vec<DrainBlockReason>,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum DrainBlockReason {
    #[error(transparent)]
    Protected(#[from] PodProtection),
    #[error("Pod has no reported managing controller.")]
    Unmanaged,
    #[error("Pod uses emptyDir local ephemeral data.")]
    LocalEphemeralData,
    #[error("Pod is already terminating.")]
    Terminating,
}

#[derive(Debug, Error)]
pub enum NodeDrainError {
    #[error("Select a Node with a valid name and UID.")]
    InvalidTarget,
    #[error("The selected credentials need permission to get nodes at cluster scope.")]
    NodeForbidden,
    #[error("The selected credentials need permission to list pods across namespaces.")]
    PodsForbidden,
    #[error("The selected Node was not found. Refresh the Node inventory.")]
    NodeNotFound,
    #[error("The selected Node was replaced. Refresh the Node inventory.")]
    NodeReplaced,
    #[error("The Kubernetes API returned an invalid Node or Pod response.")]
    InvalidResponse,
    #[error("The Pod list was incomplete or exceeded the drain preview limit.")]
    IncompletePods,
    #[error("The selected Node must already be cordoned.")]
    NodeNotCordoned,
    #[error("The drain plan changed. Review a fresh preview.")]
    PlanChanged,
    #[error("This drain review belongs to a different client. Start a new review.")]
    ScopeMismatch,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn preview_node_drain(
    config: Config,
    name: &str,
    uid: &str,
) -> Result<DrainPreview, NodeDrainError> {
    preview(&client(config)?, name, uid).await
}

pub(crate) async fn preview(
    client: &Client,
    name: &str,
    uid: &str,
) -> Result<DrainPreview, NodeDrainError> {
    if !dns_subdomain(name) || !valid_resource_uid(uid) {
        return Err(NodeDrainError::InvalidTarget);
    }
    read_node(client, name, uid).await?;
    let params = ListParams::default().fields(&format!("spec.nodeName={name}"));
    let mut pods = bounded_list::<Pod>(client, None, params)
        .await
        .map_err(|err| match err {
            ResourceListError::Forbidden { .. } => NodeDrainError::PodsForbidden,
            ResourceListError::SnapshotTooLarge(_) => NodeDrainError::IncompletePods,
            ResourceListError::InvalidResponse(_) => NodeDrainError::InvalidResponse,
            err => err.into(),
        })?;
    pods.sort_unstable_by(|left, right| {
        (&left.metadata.namespace, &left.metadata.name)
            .cmp(&(&right.metadata.namespace, &right.metadata.name))
    });
    if pods.windows(2).any(|pair| {
        pair[0].metadata.namespace == pair[1].metadata.namespace
            && pair[0].metadata.name == pair[1].metadata.name
    }) {
        return Err(NodeDrainError::InvalidResponse);
    }

    let mut eligible = Vec::new();
    let mut blocked = Vec::new();
    for pod in pods {
        pod.spec
            .as_ref()
            .filter(|spec| spec.node_name.as_deref() == Some(name))
            .ok_or(NodeDrainError::InvalidResponse)?;
        let namespace = pod
            .metadata
            .namespace
            .as_deref()
            .filter(|namespace| validate_namespace(namespace).is_ok())
            .ok_or(NodeDrainError::InvalidResponse)?;
        let pod_name = pod
            .metadata
            .name
            .as_deref()
            .filter(|name| dns_subdomain(name))
            .ok_or(NodeDrainError::InvalidResponse)?;
        let pod_uid = pod
            .metadata
            .uid
            .as_deref()
            .filter(|uid| valid_resource_uid(uid))
            .ok_or(NodeDrainError::InvalidResponse)?;
        let row = DrainPod {
            namespace: namespace.into(),
            name: pod_name.into(),
            uid: pod_uid.into(),
        };
        let reasons = block_reasons(&pod, namespace);
        if reasons.is_empty() {
            eligible.push(row);
        } else {
            blocked.push(BlockedDrainPod { pod: row, reasons });
        }
    }

    let unschedulable = read_node(client, name, uid).await?;
    Ok(DrainPreview {
        node_name: name.into(),
        node_uid: uid.into(),
        unschedulable,
        eligible,
        blocked,
        pdb_notice: "Kubernetes enforces PodDisruptionBudgets during eviction. Eligibility in this preview is provisional.",
    })
}

fn block_reasons(pod: &Pod, namespace: &str) -> Vec<DrainBlockReason> {
    let mut reasons: Vec<_> = pod_protections(pod, namespace)
        .map(DrainBlockReason::from)
        .collect();
    if !pod.metadata.owner_references.iter().flatten().any(|owner| {
        owner.controller == Some(true)
            && valid_resource_uid(&owner.uid)
            && !owner.name.is_empty()
            && !owner.kind.is_empty()
            && !owner.api_version.is_empty()
    }) {
        reasons.push(DrainBlockReason::Unmanaged);
    }
    if pod
        .spec
        .as_ref()
        .and_then(|spec| spec.volumes.as_ref())
        .into_iter()
        .flatten()
        .any(|volume| volume.empty_dir.is_some())
    {
        reasons.push(DrainBlockReason::LocalEphemeralData);
    }
    if pod.metadata.deletion_timestamp.is_some() {
        reasons.push(DrainBlockReason::Terminating);
    }
    reasons
}

async fn read_node(client: &Client, name: &str, uid: &str) -> Result<bool, NodeDrainError> {
    let request = Request::new(Node::url_path(&(), None))
        .get(name, &GetParams::default())
        .map_err(|_| ResourceListError::ClientSetup)?;
    let (status, node): (_, Value) = request_json_with_status(client, request, "nodes")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => NodeDrainError::NodeForbidden,
            ResourceListError::Api { status: 404, .. } => NodeDrainError::NodeNotFound,
            ResourceListError::InvalidResponse(_) => NodeDrainError::InvalidResponse,
            err => err.into(),
        })?;
    let meta = &node["metadata"];
    if status != StatusCode::OK
        || node["apiVersion"] != "v1"
        || node["kind"] != "Node"
        || meta["name"] != name
        || !(meta["namespace"].is_null() || meta["namespace"] == "")
    {
        return Err(NodeDrainError::InvalidResponse);
    }
    let returned_uid = meta["uid"]
        .as_str()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(NodeDrainError::InvalidResponse)?;
    if returned_uid != uid {
        return Err(NodeDrainError::NodeReplaced);
    }
    let spec = &node["spec"];
    if !spec.is_null() && !spec.is_object() {
        return Err(NodeDrainError::InvalidResponse);
    }
    match spec["unschedulable"] {
        Value::Null => Ok(false),
        Value::Bool(value) => Ok(value),
        _ => Err(NodeDrainError::InvalidResponse),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const NAME: &str = "worker.example";
    const UID: &str = "node-uid";
    const NODE: &str = "/api/v1/nodes/worker.example";
    const PODS: &str = "/api/v1/pods";

    fn fixture(steps: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut steps = VecDeque::from_iter(steps);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, status, response) = steps.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                if path == PODS {
                    let mut query = request
                        .uri()
                        .query()
                        .unwrap()
                        .split('&')
                        .filter(|pair| !pair.is_empty())
                        .collect::<Vec<_>>();
                    query.sort_unstable();
                    assert_eq!(
                        query,
                        ["fieldSelector=spec.nodeName%3Dworker.example", "limit=500"]
                    );
                } else {
                    assert_eq!(request.uri().query(), None);
                }

                async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        )
    }

    fn node(uid: &str) -> Value {
        json!({"apiVersion": "v1", "kind": "Node",
               "metadata": {"name": NAME, "uid": uid}, "spec": {"unschedulable": true}})
    }

    fn pod(namespace: &str, name: &str) -> Value {
        json!({
            "metadata": {"name": name, "namespace": namespace, "uid": format!("{name}-uid"),
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "workload",
                    "uid": "controller-uid", "controller": true
                }]},
            "spec": {"nodeName": NAME, "containers": []}
        })
    }

    fn list(items: Vec<Value>) -> Value {
        json!({"apiVersion": "v1", "kind": "PodList", "items": items})
    }

    #[tokio::test]
    async fn classifies_filtered_pods_across_namespaces_without_writes() {
        let mut daemon = pod("team", "daemon");
        daemon["metadata"]["ownerReferences"][0]["kind"] = json!("DaemonSet");
        let mut mirror = pod("team", "mirror");
        mirror["metadata"]["annotations"] =
            json!({"kubernetes.io/config.mirror": "private-mirror"});
        let mut critical = pod("team", "critical");
        critical["spec"]["priorityClassName"] = json!("system-node-critical");
        let mut local = pod("team", "local");
        local["spec"]["volumes"] = json!([{"name": "scratch", "emptyDir": {}}]);
        local["metadata"]["ownerReferences"][0]["controller"] = json!(false);
        let mut terminating = pod("team", "terminating");
        terminating["metadata"]["deletionTimestamp"] = json!("2026-01-02T03:00:00Z");
        let client = fixture([
            (NODE, StatusCode::OK, node(UID)),
            (
                PODS,
                StatusCode::OK,
                list(vec![
                    pod("kube-system", "system"),
                    daemon,
                    mirror,
                    critical,
                    local,
                    terminating,
                    pod("other-team", "eligible"),
                ]),
            ),
            (NODE, StatusCode::OK, node(UID)),
        ]);

        let plan = preview(&client, NAME, UID).await.unwrap();
        assert_eq!(plan.node_uid, UID);
        assert!(plan.unschedulable);
        assert_eq!(
            plan.eligible,
            [DrainPod {
                namespace: "other-team".into(),
                name: "eligible".into(),
                uid: "eligible-uid".into(),
            }]
        );
        let blocked: Vec<_> = plan
            .blocked
            .iter()
            .map(|row| (row.pod.name.as_str(), row.reasons.as_slice()))
            .collect();
        use DrainBlockReason::{LocalEphemeralData, Protected, Terminating, Unmanaged};
        assert_eq!(
            blocked,
            [
                ("system", &[Protected(PodProtection::SystemNamespace)][..]),
                ("critical", &[Protected(PodProtection::CriticalPriority)]),
                ("daemon", &[Protected(PodProtection::DaemonSet)]),
                ("local", &[Unmanaged, LocalEphemeralData]),
                ("mirror", &[Protected(PodProtection::Mirror)]),
                ("terminating", &[Terminating]),
            ]
        );
        assert!(plan.pdb_notice.contains("during eviction"));
        assert!(!format!("{plan:?}").contains("private-mirror"));
    }

    #[tokio::test]
    async fn rejects_denied_incomplete_and_out_of_scope_snapshots() {
        let client = fixture([(NODE, StatusCode::FORBIDDEN, json!({}))]);
        assert!(matches!(
            preview(&client, NAME, UID).await,
            Err(NodeDrainError::NodeForbidden)
        ));

        let client = fixture([
            (NODE, StatusCode::OK, node(UID)),
            (PODS, StatusCode::FORBIDDEN, json!({})),
        ]);
        assert!(matches!(
            preview(&client, NAME, UID).await,
            Err(NodeDrainError::PodsForbidden)
        ));

        let mut incomplete = list(vec![]);
        incomplete["metadata"] = json!({"remainingItemCount": 1});
        let client = fixture([
            (NODE, StatusCode::OK, node(UID)),
            (PODS, StatusCode::OK, incomplete),
        ]);
        assert!(matches!(
            preview(&client, NAME, UID).await,
            Err(NodeDrainError::IncompletePods)
        ));

        for (section, field, value) in [
            ("spec", "nodeName", json!("another-worker")),
            ("spec", "nodeName", Value::Null),
            ("metadata", "namespace", Value::Null),
            ("metadata", "uid", Value::Null),
        ] {
            let mut outside = pod("team", "outside");
            outside[section][field] = value;
            let client = fixture([
                (NODE, StatusCode::OK, node(UID)),
                (PODS, StatusCode::OK, list(vec![outside])),
            ]);
            assert!(matches!(
                preview(&client, NAME, UID).await,
                Err(NodeDrainError::InvalidResponse)
            ));
        }
    }

    #[tokio::test]
    async fn verifies_node_identity_before_and_after_the_pod_list() {
        assert!(matches!(
            preview(&fixture([]), "worker?extra", UID).await,
            Err(NodeDrainError::InvalidTarget)
        ));
        let client = fixture([(NODE, StatusCode::OK, node("other-uid"))]);
        assert!(matches!(
            preview(&client, NAME, UID).await,
            Err(NodeDrainError::NodeReplaced)
        ));

        let client = fixture([
            (NODE, StatusCode::OK, node(UID)),
            (PODS, StatusCode::OK, list(vec![])),
            (NODE, StatusCode::OK, node("other-uid")),
        ]);
        assert!(matches!(
            preview(&client, NAME, UID).await,
            Err(NodeDrainError::NodeReplaced)
        ));

        let client = fixture([
            (NODE, StatusCode::OK, node(UID)),
            (PODS, StatusCode::OK, list(vec![])),
            (NODE, StatusCode::OK, node(UID)),
        ]);
        let empty = preview(&client, NAME, UID).await.unwrap();
        assert!(empty.eligible.is_empty() && empty.blocked.is_empty());
    }
}
