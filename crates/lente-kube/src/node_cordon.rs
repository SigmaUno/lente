use std::sync::Arc;

use http::{StatusCode, header};
use k8s_openapi::api::core::v1::Node;
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_subdomain, request_json_with_status, valid_resource_uid,
};

#[derive(Clone)]
pub struct NodeCordoner {
    client: Arc<Client>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CordonSnapshot {
    pub name: String,
    pub uid: String,
    pub resource_version: String,
    pub unschedulable: bool,
}

pub struct CordonRead {
    client: Arc<Client>,
    snapshot: CordonSnapshot,
    other_spec: Map<String, Value>,
}

impl CordonRead {
    pub fn snapshot(&self) -> &CordonSnapshot {
        &self.snapshot
    }
}

pub struct CordonReview {
    read: CordonRead,
    previewed: CordonSnapshot,
    patch: Vec<u8>,
}

impl CordonReview {
    pub fn before(&self) -> &CordonSnapshot {
        self.read.snapshot()
    }

    pub fn previewed(&self) -> &CordonSnapshot {
        &self.previewed
    }
}

#[derive(Debug, Error)]
pub enum NodeCordonError {
    #[error("Select a Node with a valid name and UID.")]
    InvalidTarget,
    #[error("This Node action belongs to another client scope. Start a new review.")]
    ScopeMismatch,
    #[error("The Node already has the requested scheduling state.")]
    NoChange,
    #[error("The selected credentials need permission to {0} nodes at cluster scope.")]
    Forbidden(&'static str),
    #[error("The selected Node was not found. Refresh the Node inventory.")]
    NotFound,
    #[error("The Node changed or was replaced. Refresh it and review a new change.")]
    Conflict,
    #[error("The Kubernetes API rejected the Node patch. Refresh the Node before reviewing again.")]
    Rejected,
    #[error("The Kubernetes API returned an invalid Node response.")]
    InvalidResponse,
    #[error("The dry run returned a different Node state from the requested change.")]
    PreviewChanged,
    #[error("The Node change could not be confirmed. Refresh the Node before trying again.")]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl NodeCordoner {
    pub fn new(config: Config) -> Result<Self, NodeCordonError> {
        Ok(Self::from_client(client(config)?))
    }

    pub(crate) fn from_client(client: Client) -> Self {
        Self {
            client: Arc::new(client),
        }
    }

    pub async fn read(&self, name: &str, uid: &str) -> Result<CordonRead, NodeCordonError> {
        if !dns_subdomain(name) || !valid_resource_uid(uid) {
            return Err(NodeCordonError::InvalidTarget);
        }
        let request = Request::new(Node::url_path(&(), None))
            .get(name, &GetParams::default())
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (snapshot, other_spec) = read_node(&self.client, request, name, uid).await?;
        Ok(CordonRead {
            client: self.client.clone(),
            snapshot,
            other_spec,
        })
    }

    pub async fn preview(
        &self,
        read: CordonRead,
        unschedulable: bool,
    ) -> Result<CordonReview, NodeCordonError> {
        self.check_scope(&read)?;
        let before = read.snapshot();
        if before.unschedulable == unschedulable {
            return Err(NodeCordonError::NoChange);
        }
        let patch = serde_json::to_vec(&json!([
            {"op":"test", "path":"/metadata/uid", "value": before.uid},
            {"op":"test", "path":"/metadata/resourceVersion", "value": before.resource_version},
            {"op":"add", "path":"/spec/unschedulable", "value": unschedulable}
        ]))
        .map_err(|_| ResourceListError::ClientSetup)?;
        let (previewed, other_spec) = self.patch(before, patch.clone(), true).await?;
        if previewed.unschedulable != unschedulable || other_spec != read.other_spec {
            return Err(NodeCordonError::PreviewChanged);
        }
        Ok(CordonReview {
            read,
            previewed,
            patch,
        })
    }

    pub async fn apply(&self, review: CordonReview) -> Result<CordonSnapshot, NodeCordonError> {
        self.check_scope(&review.read)?;
        let before = review.read.snapshot();
        let (applied, other_spec) =
            self.patch(before, review.patch, false)
                .await
                .map_err(|error| match error {
                    NodeCordonError::InvalidResponse
                    | NodeCordonError::Request(
                        ResourceListError::Connection
                        | ResourceListError::Timeout(_)
                        | ResourceListError::SnapshotTooLarge(_)
                        | ResourceListError::Api {
                            status: 408 | 500..=599,
                            ..
                        },
                    ) => NodeCordonError::ApplyUnconfirmed,
                    error => error,
                })?;
        if applied.unschedulable != review.previewed.unschedulable
            || applied.resource_version == before.resource_version
            || other_spec != review.read.other_spec
        {
            return Err(NodeCordonError::ApplyUnconfirmed);
        }
        Ok(applied)
    }

    fn check_scope(&self, read: &CordonRead) -> Result<(), NodeCordonError> {
        if !Arc::ptr_eq(&self.client, &read.client) {
            return Err(NodeCordonError::ScopeMismatch);
        }
        Ok(())
    }

    async fn patch(
        &self,
        before: &CordonSnapshot,
        patch: Vec<u8>,
        dry_run: bool,
    ) -> Result<(CordonSnapshot, Map<String, Value>), NodeCordonError> {
        let collection = Node::url_path(&(), None);
        let suffix = if dry_run { "?dryRun=All" } else { "" };
        let request = http::Request::patch(format!("{collection}/{}{suffix}", before.name))
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/json-patch+json")
            .body(patch)
            .map_err(|_| ResourceListError::ClientSetup)?;
        read_node(&self.client, request, &before.name, &before.uid).await
    }
}

async fn read_node(
    client: &Client,
    request: http::Request<Vec<u8>>,
    name: &str,
    uid: &str,
) -> Result<(CordonSnapshot, Map<String, Value>), NodeCordonError> {
    let is_get = request.method() == http::Method::GET;
    let (status, mut node): (_, Value) = request_json_with_status(client, request, "Node")
        .await
        .map_err(|error| match error {
            ResourceListError::Api { status: 403, .. } => {
                NodeCordonError::Forbidden(if is_get { "get" } else { "patch" })
            }
            ResourceListError::Api { status: 404, .. } => NodeCordonError::NotFound,
            ResourceListError::Api { status: 409, .. } => NodeCordonError::Conflict,
            ResourceListError::Api {
                status: 400 | 422, ..
            } => NodeCordonError::Rejected,
            ResourceListError::InvalidResponse(_) => NodeCordonError::InvalidResponse,
            error => error.into(),
        })?;
    let metadata = &node["metadata"];
    if status != StatusCode::OK
        || node["apiVersion"] != "v1"
        || node["kind"] != "Node"
        || metadata["name"] != name
        || !(metadata["namespace"].is_null() || metadata["namespace"] == "")
    {
        return Err(NodeCordonError::InvalidResponse);
    }
    let returned_uid = metadata["uid"]
        .as_str()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(NodeCordonError::InvalidResponse)?;
    if returned_uid != uid {
        return Err(if is_get {
            NodeCordonError::Conflict
        } else {
            NodeCordonError::InvalidResponse
        });
    }
    let resource_version = metadata["resourceVersion"]
        .as_str()
        .filter(|version| valid_resource_uid(version) && version.parse::<u64>().ok() != Some(0))
        .ok_or(NodeCordonError::InvalidResponse)?
        .to_owned();
    let Value::Object(mut other_spec) = node["spec"].take() else {
        return Err(NodeCordonError::InvalidResponse);
    };
    let unschedulable = match other_spec.remove("unschedulable") {
        None => false,
        Some(Value::Bool(value)) => value,
        _ => return Err(NodeCordonError::InvalidResponse),
    };
    Ok((
        CordonSnapshot {
            name: name.into(),
            uid: uid.into(),
            resource_version,
            unschedulable,
        },
        other_spec,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use http::{Method, Response};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use tower::service_fn;

    use super::*;

    const NAME: &str = "worker.example";
    const UID: &str = "uid-worker";
    const VERSION: &str = "10";

    enum Operation {
        Get,
        Patch { dry_run: bool, unschedulable: bool },
    }

    fn fixture(steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>) -> NodeCordoner {
        let mut steps = VecDeque::from_iter(steps);
        NodeCordoner::from_client(Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (operation, status, response) = steps.pop_front().expect("unexpected request");
                async move {
                    assert_eq!(request.uri().path(), "/api/v1/nodes/worker.example");
                    match operation {
                        Operation::Get => {
                            assert_eq!(request.method(), Method::GET);
                            assert!(request.uri().query().is_none());
                        }
                        Operation::Patch {
                            dry_run,
                            unschedulable,
                        } => {
                            assert_eq!(request.method(), Method::PATCH);
                            assert_eq!(request.uri().query(), dry_run.then_some("dryRun=All"));
                            assert_eq!(
                                request.headers()[header::CONTENT_TYPE],
                                "application/json-patch+json"
                            );
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            assert_eq!(
                                serde_json::from_slice::<Value>(&body).unwrap(),
                                json!([
                                    {"op":"test","path":"/metadata/uid","value":UID},
                                    {"op":"test","path":"/metadata/resourceVersion","value":VERSION},
                                    {"op":"add","path":"/spec/unschedulable","value":unschedulable}
                                ])
                            );
                        }
                    }
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "not-a-node-namespace",
        ))
    }

    fn node(version: &str, unschedulable: Option<bool>) -> Value {
        let mut node = json!({
            "apiVersion":"v1","kind":"Node",
            "metadata":{"name":NAME,"uid":UID,"resourceVersion":version},
            "spec":{"podCIDR":"192.0.2.0/24", "taints":[{"key":"keep","effect":"NoSchedule"}]}
        });
        if let Some(value) = unschedulable {
            node["spec"]["unschedulable"] = json!(value);
        }
        node
    }

    fn attempt(
        unschedulable: bool,
        status: StatusCode,
        response: Value,
    ) -> [(Operation, StatusCode, Value); 3] {
        [
            (
                Operation::Get,
                StatusCode::OK,
                node(VERSION, Some(!unschedulable)),
            ),
            (
                Operation::Patch {
                    dry_run: true,
                    unschedulable,
                },
                StatusCode::OK,
                node("11", Some(unschedulable)),
            ),
            (
                Operation::Patch {
                    dry_run: false,
                    unschedulable,
                },
                status,
                response,
            ),
        ]
    }

    #[tokio::test]
    async fn cordons_and_uncordons_with_the_original_uid_and_version() {
        for unschedulable in [true, false] {
            let mut steps = attempt(
                unschedulable,
                StatusCode::OK,
                node("12", unschedulable.then_some(true)),
            );
            if unschedulable {
                steps[0].2 = node(VERSION, None);
            }
            let cordoner = fixture(steps);
            let read = cordoner.read(NAME, UID).await.unwrap();
            assert_eq!(read.snapshot().unschedulable, !unschedulable);
            let review = cordoner.clone().preview(read, unschedulable).await.unwrap();
            assert_eq!(review.before().resource_version, VERSION);
            assert_eq!(review.previewed().resource_version, "11");
            let applied = cordoner.apply(review).await.unwrap();
            assert_eq!(applied.resource_version, "12");
            assert_eq!(applied.unschedulable, unschedulable);
        }
    }

    #[tokio::test]
    async fn rejects_invalid_identity_and_cross_scope_handles() {
        assert!(matches!(
            fixture([]).read("../node", UID).await,
            Err(NodeCordonError::InvalidTarget)
        ));
        assert!(matches!(
            fixture([]).read(NAME, "").await,
            Err(NodeCordonError::InvalidTarget)
        ));
        let mut replacement = node(VERSION, None);
        replacement["metadata"]["uid"] = json!("replacement");
        assert!(matches!(
            fixture([(Operation::Get, StatusCode::OK, replacement)])
                .read(NAME, UID)
                .await,
            Err(NodeCordonError::Conflict)
        ));
        for (key, value) in [
            ("namespace", json!("other")),
            ("name", json!("other")),
            ("resourceVersion", json!("0")),
        ] {
            let mut invalid = node(VERSION, None);
            invalid["metadata"][key] = value;
            assert!(matches!(
                fixture([(Operation::Get, StatusCode::OK, invalid)])
                    .read(NAME, UID)
                    .await,
                Err(NodeCordonError::InvalidResponse)
            ));
        }
        let origin = fixture([(Operation::Get, StatusCode::OK, node(VERSION, None))]);
        let other = fixture([]);
        assert!(matches!(
            other
                .preview(origin.read(NAME, UID).await.unwrap(), true)
                .await,
            Err(NodeCordonError::ScopeMismatch)
        ));
        let [get, preview, _] = attempt(true, StatusCode::OK, Value::Null);
        let origin = fixture([get, preview]);
        let read = origin.read(NAME, UID).await.unwrap();
        let review = origin.preview(read, true).await.unwrap();
        assert!(matches!(
            other.apply(review).await,
            Err(NodeCordonError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn rejects_noop_and_admission_changes_during_preview() {
        let cordoner = fixture([(Operation::Get, StatusCode::OK, node(VERSION, None))]);
        let read = cordoner.read(NAME, UID).await.unwrap();
        assert!(matches!(
            cordoner.preview(read, false).await,
            Err(NodeCordonError::NoChange)
        ));

        let [get, mut preview, _] = attempt(true, StatusCode::OK, Value::Null);
        preview.2["spec"]["taints"] = json!([]);
        let cordoner = fixture([get, preview]);
        let read = cordoner.read(NAME, UID).await.unwrap();
        assert!(matches!(
            cordoner.preview(read, true).await,
            Err(NodeCordonError::PreviewChanged)
        ));
    }

    #[tokio::test]
    async fn distinguishes_rejections_and_unconfirmed_writes_without_retrying() {
        let private = json!({"message":"private fixture text"});
        let mut replacement = node("12", Some(true));
        replacement["metadata"]["uid"] = json!("replacement");
        for (status, response, expected) in [
            (
                StatusCode::FORBIDDEN,
                private.clone(),
                NodeCordonError::Forbidden("patch"),
            ),
            (
                StatusCode::CONFLICT,
                private.clone(),
                NodeCordonError::Conflict,
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                private.clone(),
                NodeCordonError::Rejected,
            ),
            (
                StatusCode::GATEWAY_TIMEOUT,
                private,
                NodeCordonError::ApplyUnconfirmed,
            ),
            (StatusCode::OK, json!({}), NodeCordonError::ApplyUnconfirmed),
            (
                StatusCode::OK,
                replacement,
                NodeCordonError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                node("12", Some(false)),
                NodeCordonError::ApplyUnconfirmed,
            ),
            (
                StatusCode::OK,
                node(VERSION, Some(true)),
                NodeCordonError::ApplyUnconfirmed,
            ),
        ] {
            let cordoner = fixture(attempt(true, status, response));
            let read = cordoner.read(NAME, UID).await.unwrap();
            let review = cordoner.preview(read, true).await.unwrap();
            let result = cordoner.apply(review).await.unwrap_err();
            assert_eq!(result.to_string(), expected.to_string());
            assert!(!format!("{result:?} {result}").contains("private fixture text"));
        }
    }
}
