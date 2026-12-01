use std::collections::HashSet;

use http::StatusCode;
use k8s_openapi::{
    api::core::v1::Pod,
    apimachinery::pkg::apis::meta::v1::{ListMeta, OwnerReference},
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{DynamicObject, GetParams, ListParams, Request, Resource},
    core::Version,
};
use thiserror::Error;

use crate::{
    discovery::{
        DiscoveredResource, DiscoveryCatalog, DiscoveryError, discover_with_client, verbs,
    },
    generic_resources::GenericObjectSummary,
    pods::pod_controller,
    resources::{
        MAX_ITEMS, ResourceListError, client, dns_subdomain, request_json_with_status,
        valid_resource_uid, validate_namespace,
    },
    trivy_report::TrivyReportKind,
};

const METADATA_VERSION: &str = "meta.k8s.io/v1";

#[derive(Debug)]
pub struct PodReportLinks {
    pub owner_kind: &'static str,
    pub owner_name: String,
    pub vulnerabilities: ReportLinks,
    pub config_audits: ReportLinks,
}

#[derive(Debug)]
pub enum ReportLinks {
    MissingApi,
    Denied,
    Incomplete,
    Unsupported,
    StaleDiscovery,
    Failed(ResourceListError),
    Ready(Vec<ReportLink>),
}

#[derive(Debug, Clone)]
pub struct ReportLink {
    pub resource: DiscoveredResource,
    pub object: GenericObjectSummary,
}

#[derive(Debug, Error)]
pub enum PodReportLinksError {
    #[error("Select a pod with a valid UID in the active namespace.")]
    InvalidSelection,
    #[error("The selected Pod identity changed. Select the current Pod to view its reports.")]
    PodChanged,
    #[error("The server did not return valid metadata for the selected Pod.")]
    InvalidMetadata,
    #[error("The selected Pod's controller could not be identified as a supported workload.")]
    UnsupportedController,
    #[error(
        "Permission denied. The selected credentials need permission to get pods in this namespace."
    )]
    PodDenied,
    #[error(transparent)]
    Request(#[from] ResourceListError),
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
}

pub async fn list_pod_report_links(
    config: Config,
    pod: &GenericObjectSummary,
) -> Result<PodReportLinks, PodReportLinksError> {
    list(&client(config)?, pod).await
}

pub(crate) async fn list(
    client: &Client,
    pod: &GenericObjectSummary,
) -> Result<PodReportLinks, PodReportLinksError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    let uid = pod
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(PodReportLinksError::InvalidSelection)?;
    if pod.namespace.as_deref() != Some(namespace) || !dns_subdomain(&pod.name) {
        return Err(PodReportLinksError::InvalidSelection);
    }
    let request = Request::new(Pod::url_path(&(), Some(namespace)))
        .get_metadata(&pod.name, &GetParams::default())
        .map_err(|_| PodReportLinksError::InvalidSelection)?;
    let (status, current): (_, MetadataItem) =
        request_json_with_status(client, request, "Pod metadata")
            .await
            .map_err(|error| match error {
                ResourceListError::Api { status: 403, .. } => PodReportLinksError::PodDenied,
                ResourceListError::Api { status: 404, .. } => PodReportLinksError::PodChanged,
                ResourceListError::Api {
                    status: 406 | 415, ..
                }
                | ResourceListError::InvalidResponse(_) => PodReportLinksError::InvalidMetadata,
                error => error.into(),
            })?;
    if status != StatusCode::OK
        || current.api_version.as_deref() != Some(METADATA_VERSION)
        || current.kind.as_deref() != Some("PartialObjectMetadata")
    {
        return Err(PodReportLinksError::InvalidMetadata);
    }
    if current.fields.namespace != namespace
        || current.fields.name != pod.name
        || current.fields.uid != uid
    {
        return Err(PodReportLinksError::PodChanged);
    }
    let owner = direct_owner(&current.fields)?;
    let catalog = discover_with_client(client).await?;
    let (vulnerabilities, config_audits) = tokio::join!(
        for_kind(client, &catalog, TrivyReportKind::Vulnerability, &owner),
        for_kind(client, &catalog, TrivyReportKind::ConfigAudit, &owner),
    );
    Ok(PodReportLinks {
        owner_kind: owner.kind,
        owner_name: owner.name.into(),
        vulnerabilities,
        config_audits,
    })
}

struct Owner<'a> {
    api_version: &'static str,
    kind: &'static str,
    name: &'a str,
    uid: &'a str,
}

fn direct_owner(fields: &MetadataFields) -> Result<Owner<'_>, PodReportLinksError> {
    let Some((api_version, kind, controller)) = pod_controller(fields.owner_references.as_deref())
        .map_err(|()| PodReportLinksError::UnsupportedController)?
    else {
        return Ok(Owner {
            api_version: "v1",
            kind: "Pod",
            name: &fields.name,
            uid: &fields.uid,
        });
    };
    Ok(Owner {
        api_version,
        kind,
        name: &controller.name,
        uid: &controller.uid,
    })
}

async fn for_kind(
    client: &Client,
    catalog: &DiscoveryCatalog,
    kind: TrivyReportKind,
    owner: &Owner<'_>,
) -> ReportLinks {
    let resource = match choose_resource(catalog, kind) {
        Ok(resource) => resource,
        Err(state) => return state,
    };
    let namespace = client.default_namespace();
    let request = Request::new(DynamicObject::url_path(&resource.api, Some(namespace)))
        .list_metadata(&ListParams::default().limit(MAX_ITEMS));
    let Ok(request) = request else {
        return ReportLinks::Unsupported;
    };
    let (status, snapshot): (_, MetadataList) =
        match request_json_with_status(client, request, "Trivy report metadata").await {
            Ok(response) => response,
            Err(ResourceListError::Api { status: 403, .. }) => return ReportLinks::Denied,
            Err(ResourceListError::Api { status: 404, .. }) => return ReportLinks::MissingApi,
            Err(
                ResourceListError::Api { status: 410, .. } | ResourceListError::SnapshotTooLarge(_),
            ) => return ReportLinks::Incomplete,
            Err(
                ResourceListError::Api {
                    status: 406 | 415, ..
                }
                | ResourceListError::InvalidResponse(_),
            ) => return ReportLinks::Unsupported,
            Err(error) => return ReportLinks::Failed(error),
        };
    if snapshot.api_version != METADATA_VERSION || snapshot.kind != "PartialObjectMetadataList" {
        return ReportLinks::Unsupported;
    }
    if status != StatusCode::OK
        || snapshot.items.len() > MAX_ITEMS as usize
        || snapshot
            .metadata
            .continue_
            .is_some_and(|token| !token.is_empty())
        || snapshot
            .metadata
            .remaining_item_count
            .is_some_and(|count| count != 0)
    {
        return ReportLinks::Incomplete;
    }

    let mut names = HashSet::new();
    let mut links = Vec::new();
    for item in snapshot.items {
        if item
            .api_version
            .as_deref()
            .is_some_and(|version| version != METADATA_VERSION)
            || item
                .kind
                .as_deref()
                .is_some_and(|kind| kind != "PartialObjectMetadata")
        {
            return ReportLinks::Unsupported;
        }
        let fields = item.fields;
        if fields.namespace != namespace
            || !dns_subdomain(&fields.name)
            || !valid_resource_uid(&fields.uid)
            || !names.insert(fields.name.clone())
        {
            return ReportLinks::Incomplete;
        }
        if fields.owner_references.iter().flatten().any(|reference| {
            reference.api_version == owner.api_version
                && reference.kind == owner.kind
                && reference.name == owner.name
                && reference.uid == owner.uid
        }) {
            links.push(ReportLink {
                resource: resource.clone(),
                object: GenericObjectSummary {
                    name: fields.name,
                    namespace: Some(fields.namespace),
                    uid: Some(fields.uid),
                },
            });
        }
    }
    links.sort_unstable_by(|left, right| left.object.name.cmp(&right.object.name));
    ReportLinks::Ready(links)
}

fn choose_resource(
    catalog: &DiscoveryCatalog,
    kind: TrivyReportKind,
) -> Result<&DiscoveredResource, ReportLinks> {
    let mut candidates = catalog
        .resources
        .iter()
        .filter(|resource| TrivyReportKind::from_resource(resource) == Some(kind))
        .peekable();
    if candidates.peek().is_none() {
        return Err(
            if catalog
                .stale_versions
                .iter()
                .any(|version| version.group == "aquasecurity.github.io")
            {
                ReportLinks::StaleDiscovery
            } else {
                ReportLinks::MissingApi
            },
        );
    }
    let Some(resource) = candidates
        .filter(|resource| {
            [verbs::LIST, verbs::GET]
                .iter()
                .all(|verb| resource.read_verbs.contains(verb))
        })
        .max_by_key(|resource| Version::parse(&resource.api.version).priority())
    else {
        return Err(ReportLinks::Unsupported);
    };
    Ok(resource)
}

#[derive(Deserialize)]
#[serde(
    crate = "k8s_openapi::serde",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct MetadataList {
    api_version: String,
    kind: String,
    #[serde(default)]
    metadata: ListMeta,
    items: Vec<MetadataItem>,
}

#[derive(Deserialize)]
#[serde(
    crate = "k8s_openapi::serde",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct MetadataItem {
    api_version: Option<String>,
    kind: Option<String>,
    #[serde(rename = "metadata")]
    fields: MetadataFields,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct MetadataFields {
    name: String,
    namespace: String,
    uid: String,
    owner_references: Option<Vec<OwnerReference>>,
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, convert::Infallible, future};

    use http::{Method, Response, header::ACCEPT};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const POD: &str = "/api/v1/namespaces/team/pods/web";
    const VULNERABILITIES: &str =
        "/apis/aquasecurity.github.io/v1beta2/namespaces/team/vulnerabilityreports";
    const AUDITS: &str = "/apis/aquasecurity.github.io/v1beta2/namespaces/team/configauditreports";

    fn fixture(entries: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut entries: HashMap<_, _> = entries
            .into_iter()
            .map(|(path, status, value)| (path, (status, value)))
            .collect();
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let path = request.uri().path();
                assert_eq!(request.method(), Method::GET);
                let (status, value) = entries
                    .remove(path)
                    .expect("unexpected request or fallback");
                match path {
                    POD => assert_eq!(
                        request.headers()[ACCEPT],
                        "application/json;as=PartialObjectMetadata;g=meta.k8s.io;v=v1",
                    ),
                    VULNERABILITIES | AUDITS => {
                        assert_eq!(request.headers().get_all(ACCEPT).iter().count(), 1);
                        assert_eq!(
                            request.headers()[ACCEPT],
                            "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1",
                        );
                        assert_eq!(request.uri().query(), Some("&limit=500"));
                    }
                    _ => {}
                }
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(value.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn selected() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("pod-current".into()),
        }
    }

    fn pod(owners: Value) -> Value {
        json!({"apiVersion":METADATA_VERSION,"kind":"PartialObjectMetadata",
            "metadata":{"name":"web","namespace":"team","uid":"pod-current","ownerReferences":owners}})
    }

    fn discovery(include_audit: bool) -> [(&'static str, StatusCode, Value); 2] {
        let mut resources = vec![json!({"resource":"vulnerabilityreports",
            "responseKind":{"kind":"VulnerabilityReport"},"scope":"Namespaced","verbs":["list","get"]})];
        if include_audit {
            resources.push(json!({"resource":"configauditreports",
                "responseKind":{"kind":"ConfigAuditReport"},"scope":"Namespaced","verbs":["list","get"]}));
        }
        [
            (
                "/api",
                StatusCode::OK,
                json!({"kind":"APIVersions","versions":[]}),
            ),
            (
                "/apis",
                StatusCode::OK,
                json!({
                    "apiVersion":"apidiscovery.k8s.io/v2","kind":"APIGroupDiscoveryList",
                    "items":[{"metadata":{"name":"aquasecurity.github.io"},"versions":[
                        {"version":"v1beta2","freshness":"Current","resources":resources}
                    ]}]
                }),
            ),
        ]
    }

    fn item(name: &str, owner: Value) -> Value {
        json!({"metadata":{"name":name,"namespace":"team","uid":format!("report-{name}"),
            "ownerReferences":[owner],"annotations":{"fixture/redact":"fixture-sensitive"}}})
    }

    fn metadata_list(items: Vec<Value>) -> Value {
        json!({"apiVersion":METADATA_VERSION,"kind":"PartialObjectMetadataList","items":items})
    }

    #[tokio::test]
    async fn links_only_reports_owned_by_the_exact_direct_controller_or_standalone_pod() {
        let owner = json!({"apiVersion":"apps/v1","kind":"ReplicaSet",
            "name":"web-rs","uid":"rs-current","controller":true});
        let old_owner = json!({"apiVersion":"apps/v1","kind":"ReplicaSet",
            "name":"web-rs","uid":"rs-old"});
        let pod_owner = json!({"apiVersion":"v1","kind":"Pod","name":"web","uid":"pod-current"});
        let client = fixture(discovery(true).into_iter().chain([
            (POD, StatusCode::OK, pod(json!([owner.clone()]))),
            (
                VULNERABILITIES,
                StatusCode::OK,
                metadata_list(vec![
                    item("current", owner.clone()),
                    item("old", old_owner.clone()),
                    item("pod-only", pod_owner.clone()),
                ]),
            ),
            (
                AUDITS,
                StatusCode::OK,
                metadata_list(vec![item("current-audit", owner)]),
            ),
        ]));
        let result = list(&client, &selected()).await.unwrap();
        assert_eq!(
            (result.owner_kind, result.owner_name.as_str()),
            ("ReplicaSet", "web-rs")
        );
        assert!(!format!("{result:?}").contains("fixture-sensitive"));
        let ReportLinks::Ready(vulns) = result.vulnerabilities else {
            panic!("expected vulnerability links")
        };
        assert_eq!(vulns.len(), 1);
        assert_eq!(vulns[0].object.name, "current");
        assert_eq!(vulns[0].object.uid.as_deref(), Some("report-current"));
        assert_eq!(vulns[0].resource.api.version, "v1beta2");
        assert!(matches!(result.config_audits, ReportLinks::Ready(links) if links.len() == 1));

        let client = fixture(discovery(false).into_iter().chain([
            (POD, StatusCode::OK, pod(Value::Null)),
            (
                VULNERABILITIES,
                StatusCode::OK,
                metadata_list(vec![
                    item("standalone", pod_owner),
                    item("other", old_owner),
                ]),
            ),
        ]));
        let result = list(&client, &selected()).await.unwrap();
        assert_eq!(result.owner_kind, "Pod");
        assert!(
            matches!(result.vulnerabilities, ReportLinks::Ready(links) if links.len() == 1 && links[0].object.name == "standalone")
        );
        assert!(matches!(result.config_audits, ReportLinks::MissingApi));
    }

    #[tokio::test]
    async fn distinguishes_empty_denied_incomplete_and_full_responses() {
        let empty = metadata_list(vec![]);
        let mut partial = empty.clone();
        partial["metadata"]["continue"] = json!("fixture-sensitive");
        let mut full = item(
            "full",
            json!({"apiVersion":"v1","kind":"Pod","name":"web","uid":"pod-current"}),
        );
        full["report"] = json!({"vulnerabilities":["fixture-sensitive"]});
        for (status, body, expected) in [
            (StatusCode::OK, empty, "empty"),
            (
                StatusCode::FORBIDDEN,
                json!({"message":"fixture-sensitive"}),
                "denied",
            ),
            (StatusCode::OK, partial, "incomplete"),
            (StatusCode::OK, metadata_list(vec![full]), "unsupported"),
        ] {
            let client = fixture(discovery(false).into_iter().chain([
                (POD, StatusCode::OK, pod(json!([]))),
                (VULNERABILITIES, status, body),
            ]));
            let result = list(&client, &selected()).await.unwrap();
            let actual = match result.vulnerabilities {
                ReportLinks::Ready(links) if links.is_empty() => "empty",
                ReportLinks::Denied => "denied",
                ReportLinks::Incomplete => "incomplete",
                ReportLinks::Unsupported => "unsupported",
                state => panic!("unexpected result {state:?}"),
            };
            assert_eq!(actual, expected);
        }

        let mut replacement = pod(json!([]));
        replacement["metadata"]["uid"] = json!("different-pod");
        let client = fixture([(POD, StatusCode::OK, replacement)]);
        assert!(matches!(
            list(&client, &selected()).await,
            Err(PodReportLinksError::PodChanged)
        ));
        let outside = GenericObjectSummary {
            namespace: Some("outside".into()),
            ..selected()
        };
        assert!(matches!(
            list(&fixture([]), &outside).await,
            Err(PodReportLinksError::InvalidSelection)
        ));
    }
}
