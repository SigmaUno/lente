use std::collections::HashSet;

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

use crate::{
    resources::{
        MAX_ITEMS, MAX_PAGES, MAX_RESPONSE_BYTES, MAX_TOTAL_ITEMS, ResourceListError, client,
        dns_label, request_body_with_limit, validate_continue_token, validate_namespace,
    },
    watch_stream::checked_version,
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
    #[error("The Secret metadata list exceeds the browser's snapshot limit.")]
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
    base_params: ListParams,
) -> Result<Vec<MetadataFields>, SecretMetadataError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace).map_err(safe_error)?;
    let mut params = base_params.clone();
    let mut resource_version: Option<Option<String>> = None;
    let mut tokens = HashSet::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;
    let mut rows = Vec::new();

    for _ in 0..MAX_PAGES {
        let request = Request::new(Secret::url_path(&(), Some(namespace)))
            .list_metadata(&params.limit(MAX_ITEMS))
            .map_err(|_| SecretMetadataError::ClientSetup)?;
        let (status, body) =
            request_body_with_limit(client, request, "Secret metadata", None, remaining_bytes)
                .await
                .map_err(|error| match error {
                    ResourceListError::Api { status: 410, .. } => {
                        SecretMetadataError::IncompleteSnapshot
                    }
                    error => safe_error(error),
                })?;
        let body = body.as_ref();
        remaining_bytes -= body.len();
        let snapshot: MetadataList<ListMeta, MetadataFields> = serde_json::from_slice(body)
            .map_err(|error| {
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

        let token = snapshot
            .metadata
            .continue_
            .filter(|token| !token.is_empty());
        let remaining = usize::try_from(snapshot.metadata.remaining_item_count.unwrap_or(0))
            .map_err(|_| SecretMetadataError::InvalidMetadata)?;
        let loaded = rows.len() + snapshot.items.len();
        if status != http::StatusCode::OK
            || snapshot.items.len() > MAX_ITEMS as usize
            || loaded > MAX_TOTAL_ITEMS
            || remaining > MAX_TOTAL_ITEMS - loaded
            || (remaining > 0 && token.is_none())
        {
            return Err(SecretMetadataError::IncompleteSnapshot);
        }

        let version = snapshot
            .metadata
            .resource_version
            .filter(|version| !version.is_empty());
        if let Some(version) = &version
            && checked_version(Some(version.clone())).is_none()
        {
            return Err(SecretMetadataError::InvalidMetadata);
        }
        match &resource_version {
            None => resource_version = Some(version),
            Some(expected) if expected != &version => {
                return Err(SecretMetadataError::InvalidMetadata);
            }
            Some(_) => {}
        }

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

        let Some(token) = token else {
            rows.sort_unstable_by(|left, right| left.name.cmp(&right.name));
            if rows.windows(2).any(|pair| pair[0].name == pair[1].name) {
                return Err(SecretMetadataError::InvalidMetadata);
            }
            return Ok(rows);
        };
        if !validate_continue_token(&token, &mut tokens) {
            return Err(SecretMetadataError::InvalidMetadata);
        }
        if loaded == MAX_TOTAL_ITEMS || remaining_bytes == 0 {
            return Err(SecretMetadataError::IncompleteSnapshot);
        }
        params = ListParams {
            continue_token: Some(token),
            ..base_params.clone()
        };
    }

    Err(SecretMetadataError::IncompleteSnapshot)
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

        let mut page1 = metadata_list(vec![item("zeta", "team")]);
        page1["metadata"] =
            json!({"resourceVersion": "3", "continue": "page-2", "remainingItemCount": 1});
        let mut page2 = metadata_list(vec![item("alpha", "team")]);
        page2["metadata"] = json!({"resourceVersion": "3"});
        let mut pages = std::collections::VecDeque::from([
            ("&limit=500", page1),
            ("&limit=500&continue=page-2", page2),
        ]);
        let paged = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (query, body) = pages.pop_front().expect("unexpected request");
                assert_eq!(request.uri().path(), PATH);
                assert_eq!(request.uri().query(), Some(query));
                let accepts: Vec<_> = request.headers().get_all(ACCEPT).iter().collect();
                assert_eq!(
                    accepts,
                    ["application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1"]
                );
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        );
        let rows = list(&paged).await.unwrap();
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
    }
}
