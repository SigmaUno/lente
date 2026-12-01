use std::{fmt, sync::Arc};

use k8s_openapi::{
    api::{
        apps::v1::Deployment,
        autoscaling::v1::{Scale, ScaleSpec},
    },
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{
    Client, Config,
    api::{PostParams, Request, Resource},
};
use thiserror::Error;

use crate::resources::{ResourceListError, client, dns_label, request_json, validate_namespace};

#[derive(Clone)]
pub struct DeploymentScaler {
    client: Arc<Client>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleSnapshot {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
    pub desired_replicas: i32,
    pub observed_replicas: Option<i32>,
}

pub struct ScaleRead {
    client: Arc<Client>,
    snapshot: ScaleSnapshot,
}

impl ScaleRead {
    pub fn snapshot(&self) -> &ScaleSnapshot {
        &self.snapshot
    }
}

impl fmt::Debug for ScaleRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScaleRead")
            .field("snapshot", &self.snapshot)
            .finish_non_exhaustive()
    }
}

pub struct ScaleReview {
    client: Arc<Client>,
    before: ScaleSnapshot,
    previewed: ScaleSnapshot,
}

impl ScaleReview {
    pub fn before(&self) -> &ScaleSnapshot {
        &self.before
    }

    pub fn previewed(&self) -> &ScaleSnapshot {
        &self.previewed
    }
}

impl fmt::Debug for ScaleReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScaleReview")
            .field("before", &self.before)
            .field("previewed", &self.previewed)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum DeploymentScaleError {
    #[error("Select a Deployment with a valid name and UID.")]
    InvalidTarget,
    #[error("Enter a non-negative replica count.")]
    InvalidReplicas,
    #[error(
        "This scale review belongs to another client scope. Start a new review in the current scope."
    )]
    ScopeMismatch,
    #[error(
        "Permission denied. The selected credentials need permission to {0} deployments/scale in this namespace."
    )]
    Forbidden(&'static str),
    #[error(
        "The selected Deployment or its scale endpoint was not found. Refresh the Deployment list."
    )]
    NotFound,
    #[error("The Deployment changed or was replaced. Refresh it and review a new scale change.")]
    Conflict,
    #[error(
        "The Kubernetes API rejected the scale request. Review the replica count and admission requirements."
    )]
    Rejected,
    #[error("The Kubernetes API returned an invalid Deployment scale response.")]
    InvalidResponse,
    #[error(
        "The server preview changed the requested replica count. Refresh the Deployment before trying again."
    )]
    PreviewChanged,
    #[error(
        "The reviewed scale result could not be confirmed. Refresh the Deployment before trying again."
    )]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl DeploymentScaler {
    /// Create on Tokio from the current context and namespace config.
    pub fn new(config: Config) -> Result<Self, DeploymentScaleError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, DeploymentScaleError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn read(&self, name: &str, uid: &str) -> Result<ScaleRead, DeploymentScaleError> {
        if name.len() > 253 || !name.split('.').all(dns_label) || !valid_token(uid) {
            return Err(DeploymentScaleError::InvalidTarget);
        }
        let namespace = self.client.default_namespace();
        let request = Request::new(Deployment::url_path(&(), Some(namespace)))
            .get_subresource("scale", name)
            .map_err(|_| DeploymentScaleError::InvalidTarget)?;
        let scale = send(&self.client, request, "get").await?;
        let snapshot = validate_scale(scale, namespace, name, uid)?;
        Ok(ScaleRead {
            client: self.client.clone(),
            snapshot,
        })
    }

    pub async fn preview(
        &self,
        read: &ScaleRead,
        replicas: i32,
    ) -> Result<ScaleReview, DeploymentScaleError> {
        self.check_scope(&read.client)?;
        if replicas < 0 {
            return Err(DeploymentScaleError::InvalidReplicas);
        }
        let before = &read.snapshot;
        let previewed = self
            .update(
                before,
                replicas,
                PostParams {
                    dry_run: true,
                    ..PostParams::default()
                },
            )
            .await?;
        if previewed.desired_replicas != replicas {
            return Err(DeploymentScaleError::PreviewChanged);
        }
        Ok(ScaleReview {
            client: self.client.clone(),
            before: before.clone(),
            previewed,
        })
    }

    pub async fn apply(&self, review: ScaleReview) -> Result<ScaleSnapshot, DeploymentScaleError> {
        self.check_scope(&review.client)?;
        let replicas = review.previewed.desired_replicas;
        let applied = self
            .update(&review.before, replicas, PostParams::default())
            .await
            .map_err(|error| match error {
                DeploymentScaleError::InvalidResponse
                | DeploymentScaleError::Request(
                    ResourceListError::Connection
                    | ResourceListError::Timeout(_)
                    | ResourceListError::SnapshotTooLarge(_)
                    | ResourceListError::Api {
                        status: 408 | 500..=599,
                        ..
                    },
                ) => DeploymentScaleError::ApplyUnconfirmed,
                error => error,
            })?;
        if applied.desired_replicas != replicas {
            return Err(DeploymentScaleError::ApplyUnconfirmed);
        }
        Ok(applied)
    }

    fn check_scope(&self, client: &Arc<Client>) -> Result<(), DeploymentScaleError> {
        if !Arc::ptr_eq(&self.client, client) {
            return Err(DeploymentScaleError::ScopeMismatch);
        }
        Ok(())
    }

    async fn update(
        &self,
        before: &ScaleSnapshot,
        replicas: i32,
        params: PostParams,
    ) -> Result<ScaleSnapshot, DeploymentScaleError> {
        let scale = Scale {
            metadata: ObjectMeta {
                name: Some(before.name.clone()),
                namespace: Some(before.namespace.clone()),
                uid: Some(before.uid.clone()),
                resource_version: Some(before.resource_version.clone()),
                ..ObjectMeta::default()
            },
            spec: Some(ScaleSpec {
                replicas: Some(replicas),
            }),
            ..Scale::default()
        };
        let data = serde_json::to_vec(&scale).map_err(|_| ResourceListError::ClientSetup)?;
        let request = Request::new(Deployment::url_path(&(), Some(&before.namespace)))
            .replace_subresource("scale", &before.name, &params, data)
            .map_err(|_| ResourceListError::ClientSetup)?;
        let scale = send(&self.client, request, "update").await?;
        let snapshot = validate_scale(scale, &before.namespace, &before.name, &before.uid);
        snapshot.map_err(|_| DeploymentScaleError::InvalidResponse)
    }
}

async fn send(
    client: &Client,
    request: http::Request<Vec<u8>>,
    verb: &'static str,
) -> Result<Scale, DeploymentScaleError> {
    request_json(client, request, "Deployment scale")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => DeploymentScaleError::Forbidden(verb),
            ResourceListError::Api { status: 404, .. } => DeploymentScaleError::NotFound,
            ResourceListError::Api { status: 409, .. } => DeploymentScaleError::Conflict,
            ResourceListError::Api {
                status: 400 | 422, ..
            } => DeploymentScaleError::Rejected,
            ResourceListError::InvalidResponse(_) => DeploymentScaleError::InvalidResponse,
            err => err.into(),
        })
}

fn validate_scale(
    scale: Scale,
    namespace: &str,
    name: &str,
    uid: &str,
) -> Result<ScaleSnapshot, DeploymentScaleError> {
    let metadata = scale.metadata;
    if metadata.name.as_deref() != Some(name) || metadata.namespace.as_deref() != Some(namespace) {
        return Err(DeploymentScaleError::InvalidResponse);
    }
    let returned_uid = metadata
        .uid
        .filter(|uid| valid_token(uid))
        .ok_or(DeploymentScaleError::InvalidResponse)?;
    if returned_uid != uid {
        return Err(DeploymentScaleError::Conflict);
    }
    // Kubernetes storage treats a numeric zero resource version as unconditional.
    let resource_version = metadata
        .resource_version
        .filter(|version| valid_token(version) && version.parse::<u64>().ok() != Some(0))
        .ok_or(DeploymentScaleError::InvalidResponse)?;
    let spec = scale.spec.ok_or(DeploymentScaleError::InvalidResponse)?;
    // The Scale API omits spec.replicas on the wire when it is zero.
    let desired_replicas = spec.replicas.unwrap_or_default();
    let observed_replicas = scale.status.map(|status| status.replicas);
    if desired_replicas < 0 || observed_replicas.is_some_and(|replicas| replicas < 0) {
        return Err(DeploymentScaleError::InvalidResponse);
    }
    Ok(ScaleSnapshot {
        namespace: namespace.into(),
        name: name.into(),
        uid: returned_uid,
        resource_version,
        desired_replicas,
        observed_replicas,
    })
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 1024
        && !token.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response, StatusCode, header::CONTENT_TYPE};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/apis/apps/v1/namespaces/team/deployments/web/scale";

    enum Operation {
        Read,
        Preview(i32),
        Apply(i32),
    }

    fn fixture(
        steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>,
    ) -> DeploymentScaler {
        let mut steps = VecDeque::from_iter(steps);
        let client = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (op, status, response) = steps.pop_front().expect("unexpected scale request");
                async move {
                    assert_eq!(request.uri().path(), PATH);
                    if let Operation::Read = op {
                        assert_eq!(request.method(), Method::GET);
                        assert!(request.uri().query().is_none());
                    } else {
                        let (replicas, dry_run) = match op {
                            Operation::Preview(replicas) => (replicas, true),
                            Operation::Apply(replicas) => (replicas, false),
                            Operation::Read => unreachable!(),
                        };
                        assert_eq!(request.method(), Method::PUT);
                        let query = request.uri().query().unwrap_or_default();
                        assert_eq!(
                            query.trim_start_matches('&'),
                            if dry_run { "dryRun=All" } else { "" }
                        );
                        assert_eq!(request.headers()[CONTENT_TYPE], "application/json");
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        assert_eq!(
                            serde_json::from_slice::<Value>(&body).unwrap(),
                            json!({
                                "apiVersion":"autoscaling/v1","kind":"Scale",
                                "metadata":{"name":"web","namespace":"team","uid":"uid-web","resourceVersion":"10"},
                                "spec":{"replicas":replicas}
                            })
                        );
                    }
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        );
        DeploymentScaler {
            client: Arc::new(client),
        }
    }

    fn scale(uid: &str, version: &str, replicas: i32) -> Value {
        json!({"apiVersion":"autoscaling/v1","kind":"Scale",
            "metadata":{"name":"web","namespace":"team","uid":uid,"resourceVersion":version},
            "spec": if replicas == 0 { json!({}) } else { json!({"replicas":replicas}) },
            "status":{"replicas":2}})
    }

    #[tokio::test]
    async fn sends_a_dry_run_then_applies_only_the_reviewed_request() {
        let scaler = fixture([
            (Operation::Read, StatusCode::OK, scale("uid-web", "10", 2)),
            (
                Operation::Preview(0),
                StatusCode::OK,
                scale("uid-web", "11", 0),
            ),
            (
                Operation::Apply(0),
                StatusCode::OK,
                scale("uid-web", "12", 0),
            ),
        ]);
        let read = scaler.read("web", "uid-web").await.unwrap();
        assert_eq!(read.snapshot().desired_replicas, 2);
        assert_eq!(read.snapshot().observed_replicas, Some(2));
        assert!(matches!(
            scaler.preview(&read, -1).await,
            Err(DeploymentScaleError::InvalidReplicas)
        ));
        let review = scaler.clone().preview(&read, 0).await.unwrap();
        assert_eq!(review.before().resource_version, "10");
        assert_eq!(review.previewed().desired_replicas, 0);
        let applied = scaler.apply(review).await.unwrap();
        assert_eq!(applied.resource_version, "12");
        assert_eq!(applied.desired_replicas, 0);
    }

    #[tokio::test]
    async fn rejects_replaced_targets_and_cross_client_reviews() {
        let replacement = fixture([(Operation::Read, StatusCode::OK, scale("new-uid", "10", 2))]);
        assert!(matches!(
            replacement.read("web", "uid-web").await,
            Err(DeploymentScaleError::Conflict)
        ));
        let unversioned = fixture([(Operation::Read, StatusCode::OK, scale("uid-web", "0", 2))]);
        assert!(matches!(
            unversioned.read("web", "uid-web").await,
            Err(DeploymentScaleError::InvalidResponse)
        ));
        let scaler = fixture([
            (Operation::Read, StatusCode::OK, scale("uid-web", "10", 2)),
            (
                Operation::Preview(4),
                StatusCode::OK,
                scale("uid-web", "10", 4),
            ),
        ]);
        let other = fixture([]);
        let read = scaler.read("web", "uid-web").await.unwrap();
        assert!(matches!(
            other.preview(&read, 4).await,
            Err(DeploymentScaleError::ScopeMismatch)
        ));
        let review = scaler.preview(&read, 4).await.unwrap();
        assert!(matches!(
            other.apply(review).await,
            Err(DeploymentScaleError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn preserves_conflicts_and_denials_without_rebasing_or_leaking_server_text() {
        let private = json!({"message":"synthetic-secret"});
        let scaler = fixture([
            (Operation::Read, StatusCode::OK, scale("uid-web", "10", 2)),
            (
                Operation::Preview(4),
                StatusCode::FORBIDDEN,
                private.clone(),
            ),
            (
                Operation::Preview(4),
                StatusCode::OK,
                scale("uid-web", "10", 3),
            ),
            (
                Operation::Preview(4),
                StatusCode::OK,
                scale("uid-web", "10", 4),
            ),
            (Operation::Apply(4), StatusCode::CONFLICT, private),
        ]);
        let read = scaler.read("web", "uid-web").await.unwrap();
        let denied = scaler.preview(&read, 4).await.unwrap_err();
        assert!(matches!(denied, DeploymentScaleError::Forbidden("update")));
        assert!(!denied.to_string().contains("synthetic-secret"));
        assert!(matches!(
            scaler.preview(&read, 4).await,
            Err(DeploymentScaleError::PreviewChanged)
        ));
        let review = scaler.preview(&read, 4).await.unwrap();
        assert!(matches!(
            scaler.apply(review).await,
            Err(DeploymentScaleError::Conflict)
        ));
    }

    #[tokio::test]
    async fn treats_an_unverifiable_apply_response_as_unconfirmed() {
        for status in [StatusCode::OK, StatusCode::REQUEST_TIMEOUT] {
            let scaler = fixture([
                (Operation::Read, StatusCode::OK, scale("uid-web", "10", 2)),
                (
                    Operation::Preview(4),
                    StatusCode::OK,
                    scale("uid-web", "10", 4),
                ),
                (Operation::Apply(4), status, json!({})),
            ]);
            let read = scaler.read("web", "uid-web").await.unwrap();
            let review = scaler.preview(&read, 4).await.unwrap();
            assert!(matches!(
                scaler.apply(review).await,
                Err(DeploymentScaleError::ApplyUnconfirmed)
            ));
        }
    }
}
