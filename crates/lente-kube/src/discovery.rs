use std::{collections::BTreeSet, time::Duration};

use http::{Request, header::ACCEPT};
use k8s_openapi::{
    apimachinery::pkg::apis::meta::v1::{APIGroupList, APIResourceList, APIVersions},
    serde::{Deserialize, de::DeserializeOwned},
};
pub use kube::discovery::{ApiResource, Scope, verbs};
use kube::{
    Client, Config,
    core::{
        GroupVersion,
        discovery::v2::{ACCEPT_AGGREGATED_DISCOVERY_V2, APIGroupDiscoveryList},
    },
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{ResourceListError, client, dns_label, dns_subdomain, request_json};

const CORE: &str = "/api";
const GROUPED: &str = "/apis";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_LEGACY_VERSIONS: usize = 64;
const MAX_CATALOG_ENTRIES: usize = 4096;

#[derive(Debug, Default)]
pub struct DiscoveryCatalog {
    pub resources: Vec<DiscoveredResource>,
    pub stale_versions: Vec<GroupVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredResource {
    pub api: ApiResource,
    pub scope: Scope,
    pub read_verbs: Vec<&'static str>,
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error(transparent)]
    Client(#[from] ResourceListError),
    #[error("Could not discover Kubernetes resources at {endpoint}. {error}")]
    Request {
        endpoint: String,
        #[source]
        error: ResourceListError,
    },
    #[error("The Kubernetes API returned invalid discovery data at {0}.")]
    InvalidResponse(String),
    #[error("The cluster advertises too many API versions for legacy discovery.")]
    TooManyVersions,
    #[error("The Kubernetes discovery catalog exceeded its entry limit.")]
    CatalogTooLarge,
    #[error("Kubernetes discovery timed out. Check cluster connectivity and retry.")]
    Timeout,
}

pub async fn discover(config: Config) -> Result<DiscoveryCatalog, DiscoveryError> {
    discover_with_client(&client(config)?).await
}

pub(crate) async fn discover_with_client(
    client: &Client,
) -> Result<DiscoveryCatalog, DiscoveryError> {
    tokio::time::timeout(DISCOVERY_TIMEOUT, catalog(client))
        .await
        .map_err(|_| DiscoveryError::Timeout)?
}

async fn catalog(client: &Client) -> Result<DiscoveryCatalog, DiscoveryError> {
    let (core, grouped): (Value, Value) =
        tokio::try_join!(get(client, CORE), get(client, GROUPED))?;
    let mut catalog = DiscoveryCatalog::default();
    let mut legacy = BTreeSet::new();
    for (root, response) in [(CORE, core), (GROUPED, grouped)] {
        match (response["kind"].as_str(), response["apiVersion"].as_str()) {
            (
                Some("APIGroupDiscoveryList"),
                Some("apidiscovery.k8s.io/v2" | "apidiscovery.k8s.io/v2beta1"),
            ) if response["items"].is_array() => {
                let groups =
                    APIGroupDiscoveryList::deserialize(&response).map_err(|_| invalid(root))?;
                add_aggregated(&mut catalog, groups, root)?;
            }
            (Some("APIVersions"), Some("v1") | None)
                if root == CORE && response["versions"].is_array() =>
            {
                let versions = APIVersions::deserialize(&response).map_err(|_| invalid(root))?;
                for version in versions.versions {
                    add_legacy(&mut legacy, "", &version, &version, root)?;
                }
            }
            (Some("APIGroupList"), Some("v1") | None)
                if root == GROUPED && response["groups"].is_array() =>
            {
                let groups = APIGroupList::deserialize(&response).map_err(|_| invalid(root))?;
                for group in groups.groups {
                    if !dns_subdomain(&group.name) {
                        return Err(invalid(root));
                    }
                    for version in group.versions {
                        add_legacy(
                            &mut legacy,
                            &group.name,
                            &version.version,
                            &version.group_version,
                            root,
                        )?;
                    }
                }
            }
            _ => return Err(invalid(root)),
        }
    }

    for (group, version) in legacy {
        let gv = GroupVersion { group, version };
        let api_version = gv.api_version();
        let root = if gv.group.is_empty() { CORE } else { GROUPED };
        let path = format!("{root}/{api_version}");
        let list: APIResourceList = get(client, &path).await?;
        if list.group_version != api_version {
            return Err(invalid(&path));
        }
        for resource in list.resources {
            if resource.name.contains('/') {
                continue;
            }
            let scope = if resource.namespaced {
                Scope::Namespaced
            } else {
                Scope::Cluster
            };
            add_resource(
                &mut catalog,
                &gv,
                &resource.name,
                &resource.kind,
                scope,
                &resource.verbs,
                &path,
            )?;
        }
    }
    catalog.resources.sort_unstable_by(|left, right| {
        (&left.api.group, &left.api.version, &left.api.plural).cmp(&(
            &right.api.group,
            &right.api.version,
            &right.api.plural,
        ))
    });
    if catalog.resources.windows(2).any(|pair| {
        pair[0].api.api_version == pair[1].api.api_version
            && pair[0].api.plural == pair[1].api.plural
    }) {
        return Err(invalid("API catalog"));
    }
    Ok(catalog)
}

fn add_aggregated(
    catalog: &mut DiscoveryCatalog,
    groups: APIGroupDiscoveryList,
    root: &str,
) -> Result<(), DiscoveryError> {
    for group in groups.items {
        let name = group
            .metadata
            .and_then(|meta| meta.name)
            .unwrap_or_default();
        if (root == CORE && !name.is_empty()) || (root == GROUPED && !dns_subdomain(&name)) {
            return Err(invalid(root));
        }
        for version in group.versions {
            let name_version = version.version.as_deref().ok_or_else(|| invalid(root))?;
            let gv = group_version(&name, name_version, root)?;
            match version.freshness.as_deref() {
                Some("Stale") => {
                    check_catalog_limit(catalog)?;
                    catalog.stale_versions.push(gv);
                    continue;
                }
                Some("Current") | None => {}
                _ => return Err(invalid(root)),
            }
            for resource in version.resources {
                let scope = match resource.scope.as_deref() {
                    Some("Namespaced") => Scope::Namespaced,
                    Some("Cluster") => Scope::Cluster,
                    _ => return Err(invalid(root)),
                };
                let plural = resource.resource.as_deref().unwrap_or_default();
                let kind = resource
                    .response_kind
                    .and_then(|kind| kind.kind)
                    .unwrap_or_default();
                add_resource(catalog, &gv, plural, &kind, scope, &resource.verbs, root)?;
            }
        }
    }
    Ok(())
}

fn add_legacy(
    versions: &mut BTreeSet<(String, String)>,
    group: &str,
    version: &str,
    advertised: &str,
    root: &str,
) -> Result<(), DiscoveryError> {
    let gv = group_version(group, version, root)?;
    if gv.api_version() != advertised {
        return Err(invalid(root));
    }
    versions.insert((gv.group, gv.version));
    if versions.len() > MAX_LEGACY_VERSIONS {
        return Err(DiscoveryError::TooManyVersions);
    }
    Ok(())
}

fn group_version(group: &str, version: &str, root: &str) -> Result<GroupVersion, DiscoveryError> {
    if version.len() > 63 || !dns_label(version) {
        return Err(invalid(root));
    }
    Ok(GroupVersion::gv(group, version))
}

fn add_resource(
    catalog: &mut DiscoveryCatalog,
    gv: &GroupVersion,
    plural: &str,
    kind: &str,
    scope: Scope,
    supported: &[String],
    endpoint: &str,
) -> Result<(), DiscoveryError> {
    let read_verbs: Vec<_> = [verbs::GET, verbs::LIST, verbs::WATCH]
        .into_iter()
        .filter(|verb| supported.iter().any(|supported| supported == verb))
        .collect();
    if read_verbs.is_empty() {
        return Ok(());
    }
    if !dns_subdomain(plural)
        || kind.trim().is_empty()
        || kind.len() > 253
        || kind.chars().any(char::is_control)
    {
        return Err(invalid(endpoint));
    }
    check_catalog_limit(catalog)?;
    catalog.resources.push(DiscoveredResource {
        api: ApiResource {
            group: gv.group.clone(),
            version: gv.version.clone(),
            api_version: gv.api_version(),
            kind: kind.into(),
            plural: plural.into(),
        },
        scope,
        read_verbs,
    });
    Ok(())
}

fn check_catalog_limit(catalog: &DiscoveryCatalog) -> Result<(), DiscoveryError> {
    if catalog.resources.len() + catalog.stale_versions.len() >= MAX_CATALOG_ENTRIES {
        return Err(DiscoveryError::CatalogTooLarge);
    }
    Ok(())
}

fn invalid(endpoint: &str) -> DiscoveryError {
    DiscoveryError::InvalidResponse(endpoint.into())
}

async fn get<T: DeserializeOwned>(client: &Client, path: &str) -> Result<T, DiscoveryError> {
    let accept = if [CORE, GROUPED].contains(&path) {
        ACCEPT_AGGREGATED_DISCOVERY_V2
    } else {
        "application/json"
    };
    let request = Request::get(path)
        .header(ACCEPT, accept)
        .body(Vec::new())
        .map_err(|_| invalid(path))?;
    request_json(client, request, "API discovery")
        .await
        .map_err(|error| DiscoveryError::Request {
            endpoint: path.into(),
            error,
        })
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, convert::Infallible, future};

    use http::{Method, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    fn fixture(responses: impl IntoIterator<Item = (&'static str, (StatusCode, Value))>) -> Client {
        let mut responses: HashMap<_, _> = responses.into_iter().collect();
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert!(request.uri().query().is_none());
                let path = request.uri().path();
                let accept = if [CORE, GROUPED].contains(&path) {
                    ACCEPT_AGGREGATED_DISCOVERY_V2
                } else {
                    "application/json"
                };
                assert_eq!(request.headers()[ACCEPT], accept);
                let (status, value) = responses
                    .remove(path)
                    .expect("unexpected discovery request");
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

    #[tokio::test]
    async fn discovers_readable_resources_and_bounds_legacy_fallback() {
        const APPS: &str = "/apis/apps/v1";
        let core = json!({
            "kind": "APIGroupDiscoveryList", "apiVersion": "apidiscovery.k8s.io/v2",
            "items": [{"versions": [
                {"version": "v1", "freshness": "Current", "resources": [{
                    "resource": "pods", "responseKind": {"kind": "Pod"}, "scope": "Namespaced",
                    "verbs": ["watch", "get", "list", "delete"], "subresources": [{"subresource": "status"}]
                }]},
                {"version": "v2", "freshness": "Stale"}
            ]}]
        });
        let groups = json!({"kind": "APIGroupList", "groups": [{"name": "apps", "versions": [
            {"groupVersion": "apps/v1", "version": "v1"},
            {"groupVersion": "apps/v1", "version": "v1"}
        ]}]});
        let apps = json!({"kind": "APIResourceList", "groupVersion": "apps/v1", "resources": [
            {"name": "widgets", "kind": "Widget", "namespaced": false, "verbs": ["list", "create"]},
            {"name": "widgets/status", "kind": "Widget", "namespaced": false, "verbs": ["get"]},
            {"name": "writeonly", "kind": "Writer", "namespaced": false, "verbs": ["create"]}
        ]});
        let ok = StatusCode::OK;
        let client = fixture([
            (CORE, (ok, core.clone())),
            (GROUPED, (ok, groups.clone())),
            (APPS, (ok, apps)),
        ]);
        let catalog = discover_with_client(&client).await.unwrap();
        assert_eq!(catalog.stale_versions, [GroupVersion::gv("", "v2")]);
        let [pods, widgets] = catalog.resources.as_slice() else {
            panic!("unexpected resource catalog")
        };
        assert_eq!(
            (&*pods.api.api_version, &*pods.api.plural, &pods.scope),
            ("v1", "pods", &Scope::Namespaced)
        );
        assert_eq!(pods.read_verbs, [verbs::GET, verbs::LIST, verbs::WATCH]);
        assert_eq!(
            (
                &*widgets.api.api_version,
                &*widgets.api.kind,
                &widgets.scope
            ),
            ("apps/v1", "Widget", &Scope::Cluster)
        );
        assert_eq!(widgets.read_verbs, [verbs::LIST]);

        let mut invalid_groups = groups.clone();
        invalid_groups["groups"][0]["versions"][0]["version"] = json!("../v1?x");
        let client = fixture([(CORE, (ok, core.clone())), (GROUPED, (ok, invalid_groups))]);
        assert!(
            matches!(discover_with_client(&client).await, Err(DiscoveryError::InvalidResponse(path)) if path == GROUPED)
        );

        let versions: Vec<_> = (1..=MAX_LEGACY_VERSIONS + 1)
            .map(|n| json!({"groupVersion": format!("apps/v{n}"), "version": format!("v{n}")}))
            .collect();
        let many =
            json!({"kind": "APIGroupList", "groups": [{"name": "apps", "versions": versions}]});
        let client = fixture([(CORE, (ok, core.clone())), (GROUPED, (ok, many))]);
        assert!(matches!(
            discover_with_client(&client).await,
            Err(DiscoveryError::TooManyVersions)
        ));

        let client = fixture([
            (CORE, (ok, core)),
            (GROUPED, (ok, groups)),
            (
                APPS,
                (StatusCode::FORBIDDEN, json!({"message":"synthetic-secret"})),
            ),
        ]);
        let error = discover_with_client(&client).await.unwrap_err();
        assert!(matches!(&error, DiscoveryError::Request {
            endpoint, error: ResourceListError::Api { status: 403, .. },
        } if endpoint == APPS));
        assert!(!error.to_string().contains("synthetic-secret"));
    }
}
