use k8s_openapi::{
    api::core::v1::Secret,
    apimachinery::pkg::apis::meta::v1::{ListMeta, Time},
    jiff::Timestamp,
    serde::{Deserialize, de::IgnoredAny},
};
use kube::{
    Client, Config,
    api::{ListParams, Request, Resource},
};
use thiserror::Error;

use crate::resources::{
    MAX_ITEMS, ResourceListError, client, dns_label, request_body_with_status, validate_namespace,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretMetadata {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub creation_timestamp: Option<Timestamp>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SecretMetadataError {
    #[error("Select a valid namespace to browse Secret metadata.")]
    InvalidNamespace,
    #[error("Approve the selected context's credential command before listing Secret metadata.")]
    CredentialApprovalRequired,
    #[error("The selected credentials could not be used to list Secret metadata.")]
    Credentials,
    #[error("The Kubernetes client could not be configured for this context.")]
    ClientSetup,
    #[error(
        "Permission denied. The selected credentials need permission to list secrets in this namespace."
    )]
    Forbidden,
    #[error("The server did not provide a valid metadata-only Secret list.")]
    UnsupportedRepresentation,
    #[error("The server returned invalid or out-of-scope Secret metadata.")]
    InvalidMetadata,
    #[error("The Secret metadata list exceeds the browser's single-page limit.")]
    IncompleteSnapshot,
    #[error("The Secret metadata response exceeds the browser's size limit.")]
    TooLarge,
    #[error("The Secret metadata request timed out.")]
    Timeout,
    #[error("The Kubernetes API is rate limiting requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Secret metadata list is unavailable. Check the selected context and namespace.")]
    Unavailable,
}

pub async fn list_secret_metadata(
    config: Config,
) -> Result<Vec<SecretMetadata>, SecretMetadataError> {
    list(&client(config).map_err(safe_error)?).await
}

pub(crate) async fn list(client: &Client) -> Result<Vec<SecretMetadata>, SecretMetadataError> {
    Ok(list_fields(client, ListParams::default())
        .await?
        .into_iter()
        .map(|fields| SecretMetadata {
            name: fields.name,
            namespace: fields.namespace,
            uid: fields.uid,
            creation_timestamp: fields.creation_timestamp.map(|time| time.0),
        })
        .collect())
}

pub(crate) async fn list_fields(
    client: &Client,
    params: ListParams,
) -> Result<Vec<MetadataFields>, SecretMetadataError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace).map_err(safe_error)?;
    let request = Request::new(Secret::url_path(&(), Some(namespace)))
        .list_metadata(&params.limit(MAX_ITEMS))
        .map_err(|_| SecretMetadataError::ClientSetup)?;
    let (status, body) = request_body_with_status(client, request, "Secret metadata", None)
        .await
        .map_err(safe_error)?;
    let body = body.as_ref();
    let snapshot: MetadataList<ListMeta, MetadataFields> =
        serde_json::from_slice(body).map_err(|error| {
            if error.is_syntax()
                || error.is_eof()
                || serde_json::from_slice::<MetadataList<IgnoredAny, IgnoredAny>>(body)
                    .is_ok_and(|shape| shape.is_metadata())
            {
                SecretMetadataError::InvalidMetadata
            } else {
                SecretMetadataError::UnsupportedRepresentation
            }
        })?;
    if !snapshot.is_metadata() {
        return Err(SecretMetadataError::UnsupportedRepresentation);
    }
    // simplify: Require one complete page; use bounded metadata-only pagination for larger lists.
    if status != http::StatusCode::OK
        || snapshot.items.len() > MAX_ITEMS as usize
        || snapshot
            .metadata
            .remaining_item_count
            .is_some_and(|count| count != 0)
        || snapshot
            .metadata
            .continue_
            .is_some_and(|token| !token.is_empty())
    {
        return Err(SecretMetadataError::IncompleteSnapshot);
    }
    let mut rows = Vec::with_capacity(snapshot.items.len());
    for item in snapshot.items {
        let fields = item.metadata;
        if fields.namespace != namespace
            || fields.name.len() > 253
            || !fields.name.split('.').all(dns_label)
            || fields.uid.is_empty()
            || fields
                .uid
                .chars()
                .any(|value| value.is_control() || value.is_whitespace())
        {
            return Err(SecretMetadataError::InvalidMetadata);
        }
        rows.push(fields);
    }
    rows.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    if rows.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(SecretMetadataError::InvalidMetadata);
    }
    Ok(rows)
}

#[derive(Deserialize)]
#[serde(
    crate = "k8s_openapi::serde",
    rename_all = "camelCase",
    deny_unknown_fields,
    bound(deserialize = "L: Deserialize<'de> + Default, M: Deserialize<'de>")
)]
struct MetadataList<L, M> {
    api_version: String,
    kind: String,
    #[serde(default)]
    metadata: L,
    items: Vec<MetadataItem<M>>,
}

impl<L, M> MetadataList<L, M> {
    fn is_metadata(&self) -> bool {
        self.api_version == "meta.k8s.io/v1"
            && self.kind == "PartialObjectMetadataList"
            && self.items.iter().all(|item| {
                item.api_version
                    .as_deref()
                    .is_none_or(|version| version == "meta.k8s.io/v1")
                    && item
                        .kind
                        .as_deref()
                        .is_none_or(|kind| kind == "PartialObjectMetadata")
            })
    }
}

#[derive(Deserialize)]
#[serde(
    crate = "k8s_openapi::serde",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct MetadataItem<M> {
    api_version: Option<String>,
    kind: Option<String>,
    metadata: M,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub(crate) struct MetadataFields {
    pub(crate) name: String,
    namespace: String,
    uid: String,
    pub(crate) creation_timestamp: Option<Time>,
    pub(crate) labels: Option<HelmLabels>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub(crate) struct HelmLabels {
    pub(crate) owner: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) status: Option<String>,
}

pub(crate) fn safe_error(error: ResourceListError) -> SecretMetadataError {
    match error {
        ResourceListError::InvalidNamespace => SecretMetadataError::InvalidNamespace,
        ResourceListError::CredentialCommandRequiresApproval => {
            SecretMetadataError::CredentialApprovalRequired
        }
        ResourceListError::Credentials | ResourceListError::Unauthorized => {
            SecretMetadataError::Credentials
        }
        ResourceListError::ClientSetup | ResourceListError::UnsupportedProxy => {
            SecretMetadataError::ClientSetup
        }
        ResourceListError::Api { status: 403, .. } | ResourceListError::Forbidden { .. } => {
            SecretMetadataError::Forbidden
        }
        ResourceListError::Api {
            status: 406 | 415, ..
        } => SecretMetadataError::UnsupportedRepresentation,
        ResourceListError::SnapshotTooLarge(_) => SecretMetadataError::TooLarge,
        ResourceListError::Timeout(_) => SecretMetadataError::Timeout,
        ResourceListError::RateLimited => SecretMetadataError::RateLimited,
        _ => SecretMetadataError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Response, StatusCode, header::ACCEPT};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/api/v1/namespaces/team/secrets";
    const TIMESTAMP: &str = "2026-11-30T12:30:00Z";
    const PRIVATE: &str = "synthetic-private-value";

    fn fixture(namespace: &str, status: StatusCode, body: Vec<u8>) -> Client {
        let mut body = Some(body);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), PATH);
                assert_eq!(request.uri().query(), Some("&limit=500"));
                let accepts: Vec<_> = request.headers().get_all(ACCEPT).iter().collect();
                assert_eq!(
                    accepts,
                    ["application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1"]
                );
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(
                            body.take().expect("unexpected retry or fallback"),
                        ))
                        .unwrap(),
                ))
            }),
            namespace,
        )
    }

    fn metadata_list(items: Vec<Value>) -> Value {
        json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","items":items})
    }

    fn item(name: &str, namespace: &str) -> Value {
        json!({"metadata":{"name":name,"namespace":namespace,"uid":"uid-fixture"}})
    }

    #[tokio::test]
    async fn exposes_only_validated_metadata_fields() {
        let body = metadata_list(vec![
            item("second", "team"),
            json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata",
                "metadata":{"name":"first","namespace":"team","uid":"uid-first",
                    "creationTimestamp":TIMESTAMP,"labels":{"internal":PRIVATE},
                    "annotations":{"example.test/private":PRIVATE},"resourceVersion":"private-version"}}),
        ]);
        let client = fixture("team", StatusCode::OK, body.to_string().into_bytes());
        let rows = list(&client).await.unwrap();
        assert_eq!(
            rows,
            [
                SecretMetadata {
                    name: "first".into(),
                    namespace: "team".into(),
                    uid: "uid-first".into(),
                    creation_timestamp: Some(TIMESTAMP.parse().unwrap())
                },
                SecretMetadata {
                    name: "second".into(),
                    namespace: "team".into(),
                    uid: "uid-fixture".into(),
                    creation_timestamp: None
                },
            ]
        );
        let debug = format!("{rows:?}");
        assert!(!debug.contains(PRIVATE));
        assert!(!debug.contains("private-version"));
    }

    #[tokio::test]
    async fn rejects_full_objects_and_server_diagnostics_without_fallback() {
        let full = json!({"kind":"Secret","apiVersion":"v1",
            "metadata":{"name":"first","namespace":"team","uid":"uid-first"},"data":{"payload":PRIVATE}});
        let mut disguised = item("first", "team");
        disguised["data"] = json!({"payload":PRIVATE});
        for (status, body, expected) in [
            (
                StatusCode::FORBIDDEN,
                json!({"message":PRIVATE}),
                SecretMetadataError::Forbidden,
            ),
            (
                StatusCode::NOT_ACCEPTABLE,
                json!({"message":PRIVATE}),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                json!({"apiVersion":"v1","kind":"SecretList","items":[full]}),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                metadata_list(vec![disguised]),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                json!({"apiVersion":"v1","kind":"List","items":[]}),
                SecretMetadataError::UnsupportedRepresentation,
            ),
        ] {
            let client = fixture("team", status, body.to_string().into_bytes());
            let error = list(&client).await.unwrap_err();
            assert_eq!(error, expected);
            assert!(!format!("{error:?} {error}").contains(PRIVATE));
        }
    }

    #[tokio::test]
    async fn enforces_scope_and_snapshot_bounds() {
        let oversized = vec![b' '; 8 * 1024 * 1024 + 1];
        let client = fixture("team", StatusCode::OK, oversized);
        assert_eq!(list(&client).await, Err(SecretMetadataError::TooLarge));
        let client = fixture("other/invalid", StatusCode::OK, Vec::new());
        assert_eq!(
            list(&client).await,
            Err(SecretMetadataError::InvalidNamespace)
        );

        let mut continued = metadata_list(Vec::new());
        continued["metadata"] = json!({"continue":PRIVATE});
        let mut remaining = metadata_list(Vec::new());
        remaining["metadata"] = json!({"remainingItemCount":1});
        for (body, expected) in [
            (
                metadata_list(vec![item("outside", "other")]),
                SecretMetadataError::InvalidMetadata,
            ),
            (
                metadata_list(vec![item("over-limit", "team"); MAX_ITEMS as usize + 1]),
                SecretMetadataError::IncompleteSnapshot,
            ),
            (continued, SecretMetadataError::IncompleteSnapshot),
            (remaining, SecretMetadataError::IncompleteSnapshot),
        ] {
            let client = fixture("team", StatusCode::OK, body.to_string().into_bytes());
            assert_eq!(list(&client).await, Err(expected));
        }
        let partial = metadata_list(vec![item("partial", "team")]);
        let client = fixture(
            "team",
            StatusCode::PARTIAL_CONTENT,
            partial.to_string().into_bytes(),
        );
        assert_eq!(
            list(&client).await,
            Err(SecretMetadataError::IncompleteSnapshot)
        );
    }
}
