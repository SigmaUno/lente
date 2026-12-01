use std::collections::HashSet;

use http::StatusCode;
use k8s_openapi::{api::core::v1::Node, serde::Deserialize};
use kube::{
    Client, Config,
    api::{ListParams, ObjectList, Request, Resource},
};
use thiserror::Error;

use crate::{
    resources::{
        MAX_ITEMS, MAX_PAGES, MAX_RESPONSE_BYTES, MAX_TOTAL_ITEMS, ResourceListError, client,
        dns_subdomain, request_body_with_limit, validate_continue_token,
    },
    watch_stream::checked_version,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeReadyState {
    Ready,
    NotReady,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSummary {
    pub name: String,
    pub uid: String,
    pub ready: NodeReadyState,
    /// Whether spec.unschedulable is unset or false.
    pub schedulable: bool,
    pub kubelet_version: Option<String>,
    pub operating_system: Option<String>,
    pub architecture: Option<String>,
    pub region: Option<String>,
    pub zone: Option<String>,
    pub node_pool: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum NodeInventoryError {
    #[error("The selected credentials need permission to list nodes at cluster scope.")]
    Forbidden,
    #[error("The Node inventory exceeds the browser's snapshot limit.")]
    IncompleteSnapshot,
    #[error("The Kubernetes API returned an invalid or out-of-scope Node list.")]
    InvalidResponse,
    #[error("The Node inventory response exceeds the browser's size limit.")]
    TooLarge,
    #[error("The Node inventory request timed out.")]
    Timeout,
    #[error("The selected credentials could not be used to list nodes.")]
    Credentials,
    #[error("The Kubernetes client could not be configured for this context.")]
    ClientSetup,
    #[error("The Node inventory is unavailable. Check the selected context.")]
    Unavailable,
}

pub async fn list_nodes(config: Config) -> Result<Vec<NodeSummary>, NodeInventoryError> {
    list(&client(config).map_err(safe_error)?).await
}

pub(crate) async fn list(client: &Client) -> Result<Vec<NodeSummary>, NodeInventoryError> {
    let mut params = ListParams::default().limit(MAX_ITEMS);
    let mut resource_version: Option<Option<String>> = None;
    let mut tokens = HashSet::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;
    let mut entries = Vec::new();

    for _ in 0..MAX_PAGES {
        let request = Request::new(Node::url_path(&(), None))
            .list(&params)
            .map_err(|_| NodeInventoryError::ClientSetup)?;
        let (status, bytes) =
            request_body_with_limit(client, request, "nodes", None, remaining_bytes)
                .await
                .map_err(|error| match error {
                    ResourceListError::Api { status: 410, .. } => {
                        NodeInventoryError::IncompleteSnapshot
                    }
                    error => safe_error(error),
                })?;
        remaining_bytes -= bytes.as_ref().len();
        let snapshot: ObjectList<NodeEntry> = serde_json::from_slice(bytes.as_ref())
            .map_err(|_| NodeInventoryError::InvalidResponse)?;
        if snapshot.types.api_version != "v1" || snapshot.types.kind != "NodeList" {
            return Err(NodeInventoryError::InvalidResponse);
        }

        let token = snapshot
            .metadata
            .continue_
            .filter(|token| !token.is_empty());
        let remaining = usize::try_from(snapshot.metadata.remaining_item_count.unwrap_or(0))
            .map_err(|_| NodeInventoryError::InvalidResponse)?;
        let loaded = entries.len() + snapshot.items.len();
        if status != StatusCode::OK
            || snapshot.items.len() > MAX_ITEMS as usize
            || loaded > MAX_TOTAL_ITEMS
            || remaining > MAX_TOTAL_ITEMS - loaded
            || (remaining > 0 && token.is_none())
        {
            return Err(NodeInventoryError::IncompleteSnapshot);
        }

        let version = snapshot
            .metadata
            .resource_version
            .filter(|version| !version.is_empty());
        if let Some(version) = &version
            && checked_version(Some(version.clone())).is_none()
        {
            return Err(NodeInventoryError::InvalidResponse);
        }
        match &resource_version {
            None => resource_version = Some(version),
            Some(expected) if expected != &version => {
                return Err(NodeInventoryError::InvalidResponse);
            }
            Some(_) => {}
        }

        entries.extend(snapshot.items);

        let Some(token) = token else {
            let mut nodes: Vec<_> = entries
                .into_iter()
                .map(NodeEntry::summarize)
                .collect::<Result<_, _>>()?;
            nodes.sort_unstable_by(|left, right| left.name.cmp(&right.name));
            if nodes.windows(2).any(|pair| pair[0].name == pair[1].name) {
                return Err(NodeInventoryError::InvalidResponse);
            }
            return Ok(nodes);
        };
        if !validate_continue_token(&token, &mut tokens) {
            return Err(NodeInventoryError::InvalidResponse);
        }
        if loaded == MAX_TOTAL_ITEMS || remaining_bytes == 0 {
            return Err(NodeInventoryError::IncompleteSnapshot);
        }
        params = ListParams::default()
            .limit(MAX_ITEMS)
            .continue_token(&token);
    }

    Err(NodeInventoryError::IncompleteSnapshot)
}

#[derive(Clone, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct NodeEntry {
    api_version: Option<String>,
    kind: Option<String>,
    metadata: NodeMetadata,
    spec: Option<NodeScheduling>,
    status: Option<NodeStatus>,
}

#[derive(Clone, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct NodeMetadata {
    name: String,
    uid: String,
    namespace: Option<String>,
    labels: Option<NodeLabels>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct NodeLabels {
    #[serde(rename = "topology.kubernetes.io/region")]
    region: Option<String>,
    #[serde(rename = "topology.kubernetes.io/zone")]
    zone: Option<String>,
    #[serde(rename = "cloud.google.com/gke-nodepool")]
    gke_pool: Option<String>,
    #[serde(rename = "eks.amazonaws.com/nodegroup")]
    eks_group: Option<String>,
    #[serde(rename = "kubernetes.azure.com/agentpool")]
    aks_pool: Option<String>,
    #[serde(rename = "karpenter.sh/nodepool")]
    karpenter_pool: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct NodeScheduling {
    unschedulable: Option<bool>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct NodeStatus {
    conditions: Option<Vec<NodeCondition>>,
    node_info: Option<NodeInfo>,
}

#[derive(Clone, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct NodeCondition {
    #[serde(rename = "type")]
    kind: String,
    status: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct NodeInfo {
    kubelet_version: Option<String>,
    operating_system: Option<String>,
    architecture: Option<String>,
}

impl NodeEntry {
    fn summarize(self) -> Result<NodeSummary, NodeInventoryError> {
        let metadata = self.metadata;
        if metadata
            .namespace
            .is_some_and(|namespace| !namespace.is_empty())
            || !dns_subdomain(&metadata.name)
            || metadata.uid.is_empty()
            || metadata
                .uid
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            || self
                .api_version
                .as_deref()
                .is_some_and(|version| version != "v1")
            || self.kind.as_deref().is_some_and(|kind| kind != "Node")
        {
            return Err(NodeInventoryError::InvalidResponse);
        }
        let labels = metadata.labels.unwrap_or_default();
        let status = self.status.unwrap_or_default();
        let ready = status
            .conditions
            .iter()
            .flatten()
            .find(|condition| condition.kind == "Ready");
        let info = status.node_info.unwrap_or_default();
        let [gke, eks, aks, karpenter] = [
            labels.gke_pool,
            labels.eks_group,
            labels.aks_pool,
            labels.karpenter_pool,
        ]
        .map(nonempty);
        Ok(NodeSummary {
            name: metadata.name,
            uid: metadata.uid,
            ready: match ready.and_then(|condition| condition.status.as_deref()) {
                Some("True") => NodeReadyState::Ready,
                Some("False") => NodeReadyState::NotReady,
                _ => NodeReadyState::Unknown,
            },
            schedulable: !self
                .spec
                .and_then(|spec| spec.unschedulable)
                .unwrap_or_default(),
            kubelet_version: nonempty(info.kubelet_version),
            operating_system: nonempty(info.operating_system),
            architecture: nonempty(info.architecture),
            region: nonempty(labels.region),
            zone: nonempty(labels.zone),
            node_pool: gke.or(eks).or(aks).or(karpenter),
        })
    }
}

pub(crate) fn summarize_core_node(node: Node) -> Result<NodeSummary, NodeInventoryError> {
    let metadata = node.metadata;
    let name = metadata
        .name
        .filter(|name| dns_subdomain(name))
        .ok_or(NodeInventoryError::InvalidResponse)?;
    let uid = metadata
        .uid
        .filter(|uid| !uid.is_empty() && !uid.chars().any(|c| c.is_control() || c.is_whitespace()))
        .ok_or(NodeInventoryError::InvalidResponse)?;
    if metadata
        .namespace
        .is_some_and(|namespace| !namespace.is_empty())
    {
        return Err(NodeInventoryError::InvalidResponse);
    }
    let labels = metadata.labels.unwrap_or_default();
    let label = |key: &str| nonempty(labels.get(key).cloned());
    let status = node.status.unwrap_or_default();
    let ready = status
        .conditions
        .iter()
        .flatten()
        .find(|condition| condition.type_ == "Ready");
    let info = status.node_info.unwrap_or_default();
    Ok(NodeSummary {
        name,
        uid,
        ready: match ready.map(|condition| condition.status.as_str()) {
            Some("True") => NodeReadyState::Ready,
            Some("False") => NodeReadyState::NotReady,
            _ => NodeReadyState::Unknown,
        },
        schedulable: !node
            .spec
            .and_then(|spec| spec.unschedulable)
            .unwrap_or_default(),
        kubelet_version: nonempty(Some(info.kubelet_version)),
        operating_system: nonempty(Some(info.operating_system)),
        architecture: nonempty(Some(info.architecture)),
        region: label("topology.kubernetes.io/region"),
        zone: label("topology.kubernetes.io/zone"),
        node_pool: label("cloud.google.com/gke-nodepool")
            .or_else(|| label("eks.amazonaws.com/nodegroup"))
            .or_else(|| label("kubernetes.azure.com/agentpool"))
            .or_else(|| label("karpenter.sh/nodepool")),
    })
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
}

fn safe_error(error: ResourceListError) -> NodeInventoryError {
    match error {
        ResourceListError::Api { status: 403, .. } => NodeInventoryError::Forbidden,
        ResourceListError::SnapshotTooLarge(_) => NodeInventoryError::TooLarge,
        ResourceListError::InvalidResponse(_) => NodeInventoryError::InvalidResponse,
        ResourceListError::Timeout(_) => NodeInventoryError::Timeout,
        ResourceListError::Credentials
        | ResourceListError::Unauthorized
        | ResourceListError::CredentialCommandRequiresApproval
        | ResourceListError::CredentialRefresh(_) => NodeInventoryError::Credentials,
        ResourceListError::ClientSetup | ResourceListError::UnsupportedProxy => {
            NodeInventoryError::ClientSetup
        }
        _ => NodeInventoryError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Response};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PRIVATE: &str = "synthetic-private-value";

    fn fixture(status: StatusCode, response: Value) -> Client {
        let mut body = Some(response.to_string().into_bytes());
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), "/api/v1/nodes");
                assert_eq!(request.uri().query(), Some("&limit=500"));
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(
                            body.take().expect("unexpected additional request"),
                        ))
                        .unwrap(),
                ))
            }),
            "selected-namespace",
        )
    }

    fn snapshot(items: Vec<Value>) -> Value {
        json!({"apiVersion":"v1","kind":"NodeList","items":items})
    }

    #[tokio::test]
    async fn projects_cluster_node_rows_and_leaves_missing_fields_absent() {
        let client = fixture(
            StatusCode::OK,
            snapshot(vec![
                json!({"metadata":{"name":"z-missing","uid":"uid-z"}}),
                json!({"apiVersion":"v1","kind":"Node",
                "metadata":{"name":"a-worker","uid":"uid-a","namespace":"",
                    "annotations":{"example.test/private":PRIVATE},"labels":{
                        "topology.kubernetes.io/region":"example-region",
                        "topology.kubernetes.io/zone":"example-zone",
                        "eks.amazonaws.com/nodegroup":"workers",
                        "example.test/private":PRIVATE}},
                "spec":{"unschedulable":true,"providerID":PRIVATE},
                "status":{"conditions":[{"type":"MemoryPressure","status":"False","message":PRIVATE},
                        {"type":"Ready","status":"True","message":PRIVATE}],
                    "nodeInfo":{"kubeletVersion":"v1.33.0","operatingSystem":"linux","architecture":"arm64","machineID":PRIVATE}}}),
                json!({"metadata":{"name":"b-not-ready","uid":"uid-b"},
                "status":{"conditions":[{"type":"Ready","status":"False"}]}}),
            ]),
        );
        let rows = list(&client).await.unwrap();
        assert_eq!(
            rows[0],
            NodeSummary {
                name: "a-worker".into(),
                uid: "uid-a".into(),
                ready: NodeReadyState::Ready,
                schedulable: false,
                kubelet_version: Some("v1.33.0".into()),
                operating_system: Some("linux".into()),
                architecture: Some("arm64".into()),
                region: Some("example-region".into()),
                zone: Some("example-zone".into()),
                node_pool: Some("workers".into()),
            }
        );
        assert_eq!(rows[1].ready, NodeReadyState::NotReady);
        assert_eq!(
            rows[2],
            NodeSummary {
                name: "z-missing".into(),
                uid: "uid-z".into(),
                ready: NodeReadyState::Unknown,
                schedulable: true,
                kubelet_version: None,
                operating_system: None,
                architecture: None,
                region: None,
                zone: None,
                node_pool: None,
            }
        );
        assert!(!format!("{rows:?}").contains(PRIVATE));
    }

    #[tokio::test]
    async fn rejects_cross_scope_denied_and_incomplete_responses() {
        let mut remaining = snapshot(Vec::new());
        remaining["metadata"] = json!({"remainingItemCount":1});
        for (status, body, expected) in [
            (
                StatusCode::OK,
                snapshot(vec![
                    json!({"metadata":{"name":"worker","uid":"uid","namespace":"other"}}),
                ]),
                NodeInventoryError::InvalidResponse,
            ),
            (
                StatusCode::FORBIDDEN,
                json!({"message":PRIVATE}),
                NodeInventoryError::Forbidden,
            ),
            (
                StatusCode::OK,
                remaining,
                NodeInventoryError::IncompleteSnapshot,
            ),
            (
                StatusCode::PARTIAL_CONTENT,
                snapshot(Vec::new()),
                NodeInventoryError::IncompleteSnapshot,
            ),
            (
                StatusCode::OK,
                snapshot(vec![
                    json!({"metadata":{"name":"worker","uid":"uid"}});
                    MAX_ITEMS as usize + 1
                ]),
                NodeInventoryError::IncompleteSnapshot,
            ),
        ] {
            let error = list(&fixture(status, body)).await.unwrap_err();
            assert_eq!(error, expected);
            assert!(!format!("{error:?} {error}").contains(PRIVATE));
        }

        let mut pages = std::collections::VecDeque::from([
            (
                "&limit=500",
                StatusCode::OK,
                json!({
                    "apiVersion": "v1",
                    "kind": "NodeList",
                    "metadata": {"resourceVersion": "9", "continue": "page-2", "remainingItemCount": 1},
                    "items": [{"metadata": {"name": "worker-b", "uid": "uid-b"}}]
                }),
            ),
            (
                "&limit=500&continue=page-2",
                StatusCode::OK,
                json!({
                    "apiVersion": "v1",
                    "kind": "NodeList",
                    "metadata": {"resourceVersion": "9"},
                    "items": [{"metadata": {"name": "worker-a", "uid": "uid-a"}}]
                }),
            ),
        ]);
        let paged = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (query, status, body) = pages.pop_front().expect("unexpected request");
                assert_eq!(request.uri().path(), "/api/v1/nodes");
                assert_eq!(request.uri().query(), Some(query));
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "default",
        );
        let rows = list(&paged).await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            ["worker-a", "worker-b"]
        );
    }
}
