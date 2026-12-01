use std::{fmt, sync::Arc};

use http::header::{ACCEPT, CONTENT_TYPE};
use k8s_openapi::{
    api::apps::v1::Deployment, apimachinery::pkg::apis::meta::v1::ObjectMeta, jiff::Timestamp,
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::resources::{ResourceListError, client, dns_label, request_json, validate_namespace};

const ANNOTATION: &str = "kubectl.kubernetes.io/restartedAt";
const ANNOTATION_PATH: &str =
    "/spec/template/metadata/annotations/kubectl.kubernetes.io~1restartedAt";

#[derive(Clone)]
pub struct DeploymentRestarter {
    client: Arc<Client>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartChange {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub base_resource_version: String,
    pub previous_restarted_at: Option<String>,
    pub restarted_at: String,
}

pub struct RestartReview {
    client: Arc<Client>,
    change: RestartChange,
    patch: Vec<u8>,
    expected_spec: Value,
}

impl RestartReview {
    pub fn change(&self) -> &RestartChange {
        &self.change
    }
}

impl fmt::Debug for RestartReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestartReview").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartOutcome {
    pub change: RestartChange,
    pub resource_version: String,
}

#[derive(Debug, Error)]
pub enum DeploymentRestartError {
    #[error("Select a Deployment with a valid name and UID.")]
    InvalidTarget,
    #[error(
        "This restart review belongs to another client scope. Start a new review in the current scope."
    )]
    ScopeMismatch,
    #[error(
        "Permission denied. The selected credentials need permission to {0} deployments in this namespace."
    )]
    Forbidden(&'static str),
    #[error("The selected Deployment was not found. Refresh the Deployment list.")]
    NotFound,
    #[error("The Deployment changed or was replaced. Refresh it and review a new restart.")]
    Conflict,
    #[error("Resume the paused Deployment before restarting its rollout.")]
    Paused,
    #[error(
        "The Kubernetes API rejected the restart patch. The Deployment may have changed. Refresh it before trying again."
    )]
    Rejected,
    #[error("The Kubernetes API returned an invalid Deployment response.")]
    InvalidResponse,
    #[error("The new restart timestamp matches the existing annotation. Start a new review.")]
    Unchanged,
    #[error(
        "The server preview did not match the timestamp-only restart. Refresh the Deployment before trying again."
    )]
    PreviewChanged,
    #[error(
        "The reviewed restart result could not be confirmed. Refresh the Deployment before trying again."
    )]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl DeploymentRestarter {
    /// Create on Tokio from the current context and namespace config.
    pub fn new(config: Config) -> Result<Self, DeploymentRestartError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, DeploymentRestartError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn preview(
        &self,
        name: &str,
        uid: &str,
    ) -> Result<RestartReview, DeploymentRestartError> {
        self.preview_at(name, uid, Timestamp::now()).await
    }

    async fn preview_at(
        &self,
        name: &str,
        uid: &str,
        timestamp: Timestamp,
    ) -> Result<RestartReview, DeploymentRestartError> {
        if name.len() > 253 || !name.split('.').all(dns_label) || !valid_token(uid) {
            return Err(DeploymentRestartError::InvalidTarget);
        }
        let namespace = self.client.default_namespace();
        let collection = Deployment::url_path(&(), Some(namespace));
        let request = Request::new(collection)
            .get(name, &GetParams::default())
            .map_err(|_| DeploymentRestartError::InvalidTarget)?;
        let mut deployment = send(&self.client, request, "get").await?;
        let base_resource_version = deployment
            .resource_version(namespace, name, uid)?
            .to_owned();
        if deployment.spec["paused"].as_bool() == Some(true) {
            return Err(DeploymentRestartError::Paused);
        }
        let restarted_at = timestamp.to_string();
        let (patch, previous_restarted_at) = prepare_patch(
            &mut deployment.spec,
            uid,
            &base_resource_version,
            &restarted_at,
        )?;
        let change = RestartChange {
            namespace: namespace.into(),
            name: name.into(),
            uid: uid.into(),
            base_resource_version,
            previous_restarted_at,
            restarted_at,
        };
        let preview = self.patch(&change, patch.clone(), true).await?;
        preview.resource_version(namespace, name, uid)?;
        if preview.spec != deployment.spec {
            return Err(DeploymentRestartError::PreviewChanged);
        }
        Ok(RestartReview {
            client: self.client.clone(),
            change,
            patch,
            expected_spec: deployment.spec,
        })
    }

    pub async fn apply(
        &self,
        review: RestartReview,
    ) -> Result<RestartOutcome, DeploymentRestartError> {
        if !Arc::ptr_eq(&self.client, &review.client) {
            return Err(DeploymentRestartError::ScopeMismatch);
        }
        let change = review.change;
        let applied =
            self.patch(&change, review.patch, false)
                .await
                .map_err(|error| match error {
                    DeploymentRestartError::InvalidResponse
                    | DeploymentRestartError::Request(
                        ResourceListError::Connection
                        | ResourceListError::Timeout(_)
                        | ResourceListError::SnapshotTooLarge(_)
                        | ResourceListError::Api {
                            status: 408 | 500..=599,
                            ..
                        },
                    ) => DeploymentRestartError::ApplyUnconfirmed,
                    error => error,
                })?;
        let resource_version = applied
            .resource_version(&change.namespace, &change.name, &change.uid)
            .map_err(|_| DeploymentRestartError::ApplyUnconfirmed)?
            .to_owned();
        if applied.spec != review.expected_spec {
            return Err(DeploymentRestartError::ApplyUnconfirmed);
        }
        Ok(RestartOutcome {
            change,
            resource_version,
        })
    }

    async fn patch(
        &self,
        change: &RestartChange,
        body: Vec<u8>,
        dry_run: bool,
    ) -> Result<DeploymentDocument, DeploymentRestartError> {
        let collection = Deployment::url_path(&(), Some(&change.namespace));
        let suffix = if dry_run { "?dryRun=All" } else { "" };
        let request = http::Request::patch(format!("{collection}/{}{suffix}", change.name))
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json-patch+json")
            .body(body)
            .map_err(|_| ResourceListError::ClientSetup)?;
        send(&self.client, request, "patch").await
    }
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct DeploymentDocument {
    api_version: String,
    kind: String,
    metadata: ObjectMeta,
    spec: Value,
}

impl DeploymentDocument {
    fn resource_version(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
    ) -> Result<&str, DeploymentRestartError> {
        let invalid = DeploymentRestartError::InvalidResponse;
        if self.api_version != "apps/v1"
            || self.kind != "Deployment"
            || self.metadata.namespace.as_deref() != Some(namespace)
            || self.metadata.name.as_deref() != Some(name)
        {
            return Err(invalid);
        }
        let current_uid = self
            .metadata
            .uid
            .as_deref()
            .filter(|value| valid_token(value))
            .ok_or(DeploymentRestartError::InvalidResponse)?;
        if current_uid != uid {
            return Err(DeploymentRestartError::Conflict);
        }
        self.metadata
            .resource_version
            .as_deref()
            .filter(|version| valid_token(version) && version.parse::<u64>().ok() != Some(0))
            .ok_or(DeploymentRestartError::InvalidResponse)
    }
}

fn prepare_patch(
    spec: &mut Value,
    uid: &str,
    resource_version: &str,
    restarted_at: &str,
) -> Result<(Vec<u8>, Option<String>), DeploymentRestartError> {
    if !spec["template"].is_object() {
        return Err(DeploymentRestartError::InvalidResponse);
    }
    let metadata = &spec["template"]["metadata"];
    let annotations = &metadata["annotations"];
    let previous = match annotations.get(ANNOTATION) {
        Some(Value::String(value)) => Some(value.clone()),
        None => None,
        _ => return Err(DeploymentRestartError::InvalidResponse),
    };
    if previous.as_deref() == Some(restarted_at) {
        return Err(DeploymentRestartError::Unchanged);
    }
    let (path, value) = match (metadata, annotations) {
        (Value::Null, _) => (
            "/spec/template/metadata",
            json!({"annotations": {(ANNOTATION): restarted_at}}),
        ),
        (Value::Object(_), Value::Null) => (
            "/spec/template/metadata/annotations",
            json!({(ANNOTATION): restarted_at}),
        ),
        (Value::Object(_), Value::Object(_)) => (ANNOTATION_PATH, json!(restarted_at)),
        _ => return Err(DeploymentRestartError::InvalidResponse),
    };
    spec["template"]["metadata"]["annotations"][ANNOTATION] = json!(restarted_at);
    let patch = serde_json::to_vec(&json!([
        {"op":"test", "path":"/metadata/uid", "value":uid},
        {"op":"test", "path":"/metadata/resourceVersion", "value":resource_version},
        {"op":"add", "path":path, "value":value}
    ]))
    .map_err(|_| ResourceListError::ClientSetup)?;
    Ok((patch, previous))
}

async fn send(
    client: &Client,
    request: http::Request<Vec<u8>>,
    verb: &'static str,
) -> Result<DeploymentDocument, DeploymentRestartError> {
    request_json(client, request, "Deployment restart")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => DeploymentRestartError::Forbidden(verb),
            ResourceListError::Api { status: 404, .. } => DeploymentRestartError::NotFound,
            ResourceListError::Api { status: 409, .. } => DeploymentRestartError::Conflict,
            ResourceListError::Api {
                status: 400 | 422, ..
            } => DeploymentRestartError::Rejected,
            ResourceListError::InvalidResponse(_) => DeploymentRestartError::InvalidResponse,
            err => err.into(),
        })
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && !token.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response, StatusCode};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/apis/apps/v1/namespaces/team/deployments/web";
    const PREVIOUS: &str = "2026-11-01T12:30:00Z";
    const NOW: &str = "2026-11-30T12:30:00.123456789Z";

    enum Operation {
        Get,
        Preview,
        Apply,
    }

    fn fixture(
        steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>,
    ) -> DeploymentRestarter {
        let mut steps = VecDeque::from_iter(steps);
        let client = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (operation, status, response) =
                    steps.pop_front().expect("unexpected restart request");
                async move {
                    assert_eq!(request.uri().path(), PATH);
                    if matches!(operation, Operation::Get) {
                        assert_eq!(request.method(), Method::GET);
                        assert_eq!(request.uri().query(), None);
                    } else {
                        assert_eq!(request.method(), Method::PATCH);
                        assert_eq!(
                            request.uri().query(),
                            matches!(operation, Operation::Preview).then_some("dryRun=All")
                        );
                        assert_eq!(
                            request.headers()[CONTENT_TYPE],
                            "application/json-patch+json"
                        );
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        assert_eq!(
                            serde_json::from_slice::<Value>(&body).unwrap(),
                            json!([
                                {"op":"test", "path":"/metadata/uid", "value":"uid-web"},
                                {"op":"test", "path":"/metadata/resourceVersion", "value":"10"},
                                {"op":"add", "path":ANNOTATION_PATH, "value":NOW}
                            ])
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
        DeploymentRestarter::from_client(client).unwrap()
    }

    fn deployment(uid: &str, version: &str, restarted_at: &str) -> Value {
        json!({"apiVersion":"apps/v1","kind":"Deployment",
        "metadata":{"name":"web","namespace":"team","uid":uid,"resourceVersion":version},
        "spec":{"replicas":2,"template":{
            "metadata":{"labels":{"app":"web"},"annotations":{(ANNOTATION):restarted_at,"keep":"value"}},
            "spec":{"containers":[{"name":"app","image":"app:v1"}]}
        }}})
    }

    #[tokio::test]
    async fn rejects_paused_deployments_before_sending_a_patch() {
        let mut paused = deployment("uid-1", "21", PREVIOUS);
        paused["spec"]["paused"] = json!(true);
        let restarter = fixture([(Operation::Get, StatusCode::OK, paused)]);
        assert!(matches!(
            restarter.preview("web", "uid-1").await,
            Err(DeploymentRestartError::Paused)
        ));
    }

    #[tokio::test]
    async fn previews_then_applies_the_same_timestamp_and_preconditions() {
        let client = fixture([
            (
                Operation::Get,
                StatusCode::OK,
                deployment("uid-web", "10", PREVIOUS),
            ),
            (
                Operation::Preview,
                StatusCode::OK,
                deployment("uid-web", "11", NOW),
            ),
            (
                Operation::Apply,
                StatusCode::OK,
                deployment("uid-web", "12", NOW),
            ),
        ]);
        let review = client
            .preview_at("web", "uid-web", NOW.parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            review.change(),
            &RestartChange {
                namespace: "team".into(),
                name: "web".into(),
                uid: "uid-web".into(),
                base_resource_version: "10".into(),
                previous_restarted_at: Some(PREVIOUS.into()),
                restarted_at: NOW.into(),
            }
        );
        let outcome = client.clone().apply(review).await.unwrap();
        assert_eq!(outcome.change.restarted_at, NOW);
        assert_eq!(outcome.resource_version, "12");
    }

    #[tokio::test]
    async fn refuses_replaced_or_unversioned_targets_and_other_client_scopes() {
        let timestamp = NOW.parse().unwrap();
        let replaced = fixture([(
            Operation::Get,
            StatusCode::OK,
            deployment("uid-new", "10", PREVIOUS),
        )]);
        assert!(matches!(
            replaced.preview_at("web", "uid-web", timestamp).await,
            Err(DeploymentRestartError::Conflict)
        ));
        let unversioned = fixture([(
            Operation::Get,
            StatusCode::OK,
            deployment("uid-web", "0", PREVIOUS),
        )]);
        assert!(matches!(
            unversioned.preview_at("web", "uid-web", timestamp).await,
            Err(DeploymentRestartError::InvalidResponse)
        ));

        let client = fixture([
            (
                Operation::Get,
                StatusCode::OK,
                deployment("uid-web", "10", PREVIOUS),
            ),
            (
                Operation::Preview,
                StatusCode::OK,
                deployment("uid-web", "10", NOW),
            ),
        ]);
        let review = client
            .preview_at("web", "uid-web", timestamp)
            .await
            .unwrap();
        assert!(matches!(
            fixture([]).apply(review).await,
            Err(DeploymentRestartError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn surfaces_permission_failures_stale_patches_and_unexpected_previews() {
        let timestamp = NOW.parse().unwrap();
        let original = deployment("uid-web", "10", PREVIOUS);
        let private = json!({"message":"synthetic-secret"});
        let mut changed = deployment("uid-web", "10", NOW);
        changed["spec"]["replicas"] = json!(5);
        let client = fixture([
            (Operation::Get, StatusCode::OK, original.clone()),
            (Operation::Preview, StatusCode::FORBIDDEN, private.clone()),
            (Operation::Get, StatusCode::OK, original.clone()),
            (Operation::Preview, StatusCode::OK, changed),
            (Operation::Get, StatusCode::OK, original),
            (
                Operation::Preview,
                StatusCode::OK,
                deployment("uid-web", "10", NOW),
            ),
            (Operation::Apply, StatusCode::UNPROCESSABLE_ENTITY, private),
        ]);
        let denied = client
            .preview_at("web", "uid-web", timestamp)
            .await
            .unwrap_err();
        assert!(matches!(denied, DeploymentRestartError::Forbidden("patch")));
        assert!(!denied.to_string().contains("synthetic-secret"));
        assert!(matches!(
            client.preview_at("web", "uid-web", timestamp).await,
            Err(DeploymentRestartError::PreviewChanged)
        ));
        let review = client
            .preview_at("web", "uid-web", timestamp)
            .await
            .unwrap();
        let stale = client.apply(review).await.unwrap_err();
        assert!(matches!(stale, DeploymentRestartError::Rejected));
        assert!(!stale.to_string().contains("synthetic-secret"));
    }

    #[tokio::test]
    async fn reports_http_timeout_on_apply_as_unconfirmed() {
        let client = fixture([
            (
                Operation::Get,
                StatusCode::OK,
                deployment("uid-web", "10", PREVIOUS),
            ),
            (
                Operation::Preview,
                StatusCode::OK,
                deployment("uid-web", "10", NOW),
            ),
            (Operation::Apply, StatusCode::REQUEST_TIMEOUT, json!({})),
        ]);
        let review = client
            .preview_at("web", "uid-web", NOW.parse().unwrap())
            .await
            .unwrap();
        assert!(matches!(
            client.apply(review).await,
            Err(DeploymentRestartError::ApplyUnconfirmed)
        ));
    }

    #[test]
    fn adds_only_missing_annotation_parents() {
        for (mut spec, path, value) in [
            (
                json!({"template":{"metadata":{"labels":{"app":"web"}}}}),
                "/spec/template/metadata/annotations",
                json!({(ANNOTATION):NOW}),
            ),
            (
                json!({"template":{"spec":{}}}),
                "/spec/template/metadata",
                json!({"annotations":{(ANNOTATION):NOW}}),
            ),
        ] {
            let (patch, previous) = prepare_patch(&mut spec, "uid-web", "10", NOW).unwrap();
            assert_eq!(previous, None);
            assert_eq!(
                serde_json::from_slice::<Value>(&patch).unwrap()[2],
                json!({"op":"add", "path":path, "value":value})
            );
            assert_eq!(spec["template"]["metadata"]["annotations"][ANNOTATION], NOW);
        }
    }
}
