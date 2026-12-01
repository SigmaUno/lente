use std::cmp::Reverse;

use k8s_openapi::jiff::Timestamp;
use kube::{Client, Config, api::ListParams};

use crate::{
    resources::{client, dns_subdomain},
    secret_metadata::{self, MetadataFields, SecretMetadataError},
};

const STATUSES: &[&str] = &[
    "unknown",
    "deployed",
    "uninstalled",
    "superseded",
    "failed",
    "uninstalling",
    "pending-install",
    "pending-upgrade",
    "pending-rollback",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmReleaseRevision {
    pub name: String,
    pub revision: u64,
    pub status: &'static str,
    pub creation_timestamp: Option<Timestamp>,
}

pub async fn list_helm_revisions(
    config: Config,
) -> Result<Vec<HelmReleaseRevision>, SecretMetadataError> {
    list(&client(config).map_err(secret_metadata::safe_error)?).await
}

pub(crate) async fn list(client: &Client) -> Result<Vec<HelmReleaseRevision>, SecretMetadataError> {
    let fields =
        secret_metadata::list_fields(client, ListParams::default().labels("owner=helm")).await?;
    let mut revisions = fields
        .into_iter()
        .map(|fields| project(fields).ok_or(SecretMetadataError::InvalidMetadata))
        .collect::<Result<Vec<_>, _>>()?;
    revisions.sort_unstable_by(|left, right| {
        (&left.name, Reverse(left.revision)).cmp(&(&right.name, Reverse(right.revision)))
    });
    Ok(revisions)
}

fn project(fields: MetadataFields) -> Option<HelmReleaseRevision> {
    let labels = fields.labels?;
    let name = labels
        .name
        .filter(|name| name.len() <= 53 && dns_subdomain(name))?;
    let revision = labels.version.as_deref()?.parse::<u64>().ok()?;
    if labels.owner.as_deref() != Some("helm")
        || revision == 0
        || labels.version.as_deref() != Some(revision.to_string().as_str())
        || fields.name != format!("sh.helm.release.v1.{name}.v{revision}")
    {
        return None;
    }
    let status = STATUSES
        .iter()
        .copied()
        .find(|status| labels.status.as_deref() == Some(*status))?;
    Some(HelmReleaseRevision {
        name,
        revision,
        status,
        creation_timestamp: fields.creation_timestamp.map(|time| time.0),
    })
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode, header::ACCEPT};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/api/v1/namespaces/team/secrets";
    const TIME: &str = "2026-11-30T12:30:00Z";
    const PRIVATE: &str = "synthetic-private-value";

    fn fixture(status: StatusCode, body: String) -> Client {
        let mut body = Some(body);
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), PATH);
                assert_eq!(
                    request.uri().query(),
                    Some("&labelSelector=owner%3Dhelm&limit=500")
                );
                let accepts: Vec<_> = request.headers().get_all(ACCEPT).iter().collect();
                assert_eq!(
                    accepts,
                    ["application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1"]
                );
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(
                            body.take()
                                .expect("unexpected retry or fallback")
                                .into_bytes(),
                        ))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn snapshot(items: Vec<Value>) -> Value {
        json!({"kind":"PartialObjectMetadataList","apiVersion":"meta.k8s.io/v1","items":items})
    }

    fn item(name: &str, version: u64, status: &str) -> Value {
        json!({"metadata":{
            "name": format!("sh.helm.release.v1.{name}.v{version}"),
            "namespace":"team", "uid":format!("uid-{name}-{version}"),
            "creationTimestamp":TIME,
            "labels":{"owner":"helm","name":name,"version":version.to_string(),"status":status,"other":PRIVATE},
            "annotations":{"example.test/ignored":PRIVATE}
        }})
    }

    #[tokio::test]
    async fn projects_only_revision_metadata_in_release_and_descending_revision_order() {
        let body = snapshot(vec![
            item("other", 1, "failed"),
            item("app.main", 2, "superseded"),
            item("app.main", 12, "pending-upgrade"),
        ]);
        let rows = list(&fixture(StatusCode::OK, body.to_string()))
            .await
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (row.name.as_str(), row.revision, row.status))
                .collect::<Vec<_>>(),
            [
                ("app.main", 12, "pending-upgrade"),
                ("app.main", 2, "superseded"),
                ("other", 1, "failed")
            ],
        );
        assert_eq!(rows[0].creation_timestamp, Some(TIME.parse().unwrap()));
        assert!(!format!("{rows:?}").contains(PRIVATE));
        assert!(
            list(&fixture(StatusCode::OK, snapshot(vec![]).to_string()))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn rejects_inconsistent_identity_scope_and_labels() {
        let valid = item("app", 1, "deployed");
        for (label, bad) in [
            ("owner", json!("Helm")),
            ("name", json!("other")),
            ("version", json!("01")),
            ("version", json!(1)),
            ("status", json!(PRIVATE)),
        ] {
            let mut invalid = valid.clone();
            invalid["metadata"]["labels"][label] = bad;
            assert_eq!(
                list(&fixture(
                    StatusCode::OK,
                    snapshot(vec![item("good", 2, "deployed"), invalid]).to_string()
                ))
                .await,
                Err(SecretMetadataError::InvalidMetadata),
            );
        }
        let mut elsewhere = valid.clone();
        elsewhere["metadata"]["namespace"] = json!("other");
        let mut wrong_storage_name = valid.clone();
        wrong_storage_name["metadata"]["name"] = json!("sh.helm.release.v1.app.v2");
        for entries in [
            vec![elsewhere],
            vec![wrong_storage_name],
            vec![item("app", 0, "deployed")],
            vec![valid.clone(), valid],
        ] {
            assert_eq!(
                list(&fixture(StatusCode::OK, snapshot(entries).to_string())).await,
                Err(SecretMetadataError::InvalidMetadata),
            );
        }
    }

    #[tokio::test]
    async fn rejects_full_and_incomplete_responses_without_fallback() {
        let mut secret = item("app", 1, "deployed");
        secret["data"] = json!({"release":PRIVATE});
        let disguised = snapshot(vec![secret.clone()]);
        secret["apiVersion"] = json!("v1");
        secret["kind"] = json!("Secret");
        let full = json!({"kind":"SecretList","apiVersion":"v1","items":[secret]});
        let mut continued = snapshot(vec![]);
        continued["metadata"] = json!({"remainingItemCount":1});
        for (status, body, expected) in [
            (
                StatusCode::FORBIDDEN,
                json!({"message":PRIVATE}).to_string(),
                SecretMetadataError::Forbidden,
            ),
            (
                StatusCode::NOT_ACCEPTABLE,
                json!({"message":PRIVATE}).to_string(),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                full.to_string(),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                disguised.to_string(),
                SecretMetadataError::UnsupportedRepresentation,
            ),
            (
                StatusCode::OK,
                continued.to_string(),
                SecretMetadataError::IncompleteSnapshot,
            ),
            (
                StatusCode::OK,
                "{".into(),
                SecretMetadataError::InvalidMetadata,
            ),
        ] {
            let err = list(&fixture(status, body)).await.unwrap_err();
            assert_eq!(err, expected);
            assert!(!err.to_string().contains(PRIVATE));
        }
    }
}
