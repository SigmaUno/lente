use std::collections::{HashMap, HashSet};

use k8s_openapi::{
    apimachinery::pkg::apis::meta::v1::ListMeta,
    serde::{Deserialize, de::DeserializeOwned},
};
use kube::{
    Client, Config,
    api::{DynamicObject, GetParams, ListParams, Request, Resource},
    discovery::{ApiResource, Scope, verbs},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    discovery::DiscoveredResource,
    resources::{
        MAX_ITEMS, ResourceListError, client, dns_label, dns_subdomain, manifest_yaml,
        request_json_with_status, validate_namespace,
    },
};

pub mod columns;
mod watch;

pub use columns::{
    ObjectDisplayMeta, column_specs, extract_display_meta, format_age_from_rfc3339,
    object_display_key,
};
pub use watch::{
    ObjectWatchError, ObjectWatchState, ObjectWatchStatus, watch_objects,
    watch_objects_all_namespaces,
};
pub(crate) use watch::{watch_all_namespaces_with_client, watch_with_client};

const MAX_PAGES: usize = 10;
const MAX_TOTAL_ITEMS: usize = 2_000;
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 4 * 1024;
const MAX_VERSION_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericObjectSummary {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
}

impl GenericObjectSummary {
    fn metadata_bytes(&self) -> usize {
        self.name.len()
            + self.namespace.as_ref().map_or(0, String::len)
            + self.uid.as_ref().map_or(0, String::len)
    }
}

#[derive(Debug, Error)]
pub enum GenericResourceError {
    #[error("The discovered Kubernetes resource has an invalid identity. Refresh API discovery.")]
    InvalidDescriptor,
    #[error("Secrets are excluded from generic resource browsing.")]
    SecretExcluded,
    #[error("The Kubernetes API does not advertise {0} for this resource.")]
    UnsupportedVerb(&'static str),
    #[error(
        "The selected object has an invalid identity for this scope. Refresh the resource list."
    )]
    InvalidSelection,
    #[error(
        "The Kubernetes API returned an object or list that did not match the request. Refresh the resource list."
    )]
    InvalidResponse,
    #[error(
        "Permission denied. The selected credentials need permission to {0} this Kubernetes resource."
    )]
    Forbidden(&'static str),
    #[error(
        "The Kubernetes API could not find the resource or selected object. Refresh API discovery and the resource list."
    )]
    NotFound,
    #[error("The browser could not load a complete resource list within its limits.")]
    IncompleteList,
    #[error("The resource list expired. Refresh the list to start again.")]
    ListExpired,
    #[error("Could not render the resource manifest within its size limit.")]
    Manifest,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub fn is_browsable(resource: &DiscoveredResource) -> bool {
    !is_secret(&resource.api)
        && (resource.read_verbs.contains(&verbs::LIST) || resource.read_verbs.contains(&verbs::GET))
}

pub async fn list_objects(
    config: Config,
    resource: &DiscoveredResource,
) -> Result<Vec<GenericObjectSummary>, GenericResourceError> {
    list(&client(config)?, resource).await
}

pub async fn list_objects_with_display(
    config: Config,
    resource: &DiscoveredResource,
) -> Result<
    (
        Vec<GenericObjectSummary>,
        HashMap<String, ObjectDisplayMeta>,
    ),
    GenericResourceError,
> {
    list_with_display(&client(config)?, resource).await
}

pub async fn list_objects_all_namespaces_with_display(
    config: Config,
    resource: &DiscoveredResource,
) -> Result<
    (
        Vec<GenericObjectSummary>,
        HashMap<String, ObjectDisplayMeta>,
    ),
    GenericResourceError,
> {
    list_all_namespaces_with_display(&client(config)?, resource).await
}

pub async fn get_object_yaml(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<String, GenericResourceError> {
    get(&client(config)?, resource, selected).await
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct ObjectIdentity {
    api_version: Option<String>,
    kind: Option<String>,
    metadata: IdentityMetadata,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct IdentityMetadata {
    name: Option<String>,
    namespace: Option<String>,
    uid: Option<String>,
    resource_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct ObjectSnapshot {
    api_version: String,
    kind: String,
    #[serde(default)]
    metadata: ListMeta,
    items: Vec<Value>,
}

pub(crate) async fn list(
    client: &Client,
    resource: &DiscoveredResource,
) -> Result<Vec<GenericObjectSummary>, GenericResourceError> {
    list_snapshot(client, resource, false)
        .await
        .map(|snapshot| snapshot.objects)
}

pub(crate) async fn list_with_display(
    client: &Client,
    resource: &DiscoveredResource,
) -> Result<
    (
        Vec<GenericObjectSummary>,
        HashMap<String, ObjectDisplayMeta>,
    ),
    GenericResourceError,
> {
    list_snapshot(client, resource, false)
        .await
        .map(|snapshot| (snapshot.objects, snapshot.display))
}

pub(crate) async fn list_all_namespaces_with_display(
    client: &Client,
    resource: &DiscoveredResource,
) -> Result<
    (
        Vec<GenericObjectSummary>,
        HashMap<String, ObjectDisplayMeta>,
    ),
    GenericResourceError,
> {
    list_snapshot(client, resource, true)
        .await
        .map(|snapshot| (snapshot.objects, snapshot.display))
}

struct ListSnapshot {
    objects: Vec<GenericObjectSummary>,
    display: HashMap<String, ObjectDisplayMeta>,
    resource_version: Option<String>,
    metadata_bytes: usize,
}

async fn list_snapshot(
    client: &Client,
    resource: &DiscoveredResource,
    all_namespaces: bool,
) -> Result<ListSnapshot, GenericResourceError> {
    let (collection, namespace) = collection_scoped(client, resource, verbs::LIST, all_namespaces)?;
    let any_namespace = all_namespaces && matches!(resource.scope, Scope::Namespaced);
    let api = &resource.api;
    let standard_kind = format!("{}List", api.kind);
    let mut params = ListParams::default().limit(MAX_ITEMS);
    let mut list_kind = None;
    let mut resource_version = None;
    let mut seen_tokens = HashSet::new();
    let mut objects = Vec::new();
    let mut display = HashMap::new();
    let mut metadata_bytes = 0;

    for _ in 0..MAX_PAGES {
        let request = collection
            .list(&params)
            .map_err(|_| GenericResourceError::InvalidDescriptor)?;
        let snapshot: ObjectSnapshot = read(client, request, verbs::LIST).await?;
        if snapshot.api_version != api.api_version
            || !valid_kind(&snapshot.kind)
            || snapshot.kind == api.kind
            || snapshot.kind != *list_kind.get_or_insert_with(|| snapshot.kind.clone())
        {
            return Err(GenericResourceError::InvalidResponse);
        }
        let version = snapshot
            .metadata
            .resource_version
            .filter(|version| !version.is_empty());
        if version
            .as_ref()
            .is_some_and(|version| version.len() > MAX_VERSION_BYTES)
            || &version != resource_version.get_or_insert_with(|| version.clone())
        {
            return Err(GenericResourceError::InvalidResponse);
        }
        if snapshot.items.len() > MAX_ITEMS as usize
            || objects.len() + snapshot.items.len() > MAX_TOTAL_ITEMS
        {
            return Err(GenericResourceError::IncompleteList);
        }
        let token = snapshot
            .metadata
            .continue_
            .filter(|token| !token.is_empty());
        if token.as_ref().is_some_and(|token| {
            token.len() > MAX_TOKEN_BYTES
                || token.trim().is_empty()
                || token.chars().any(char::is_control)
                || !seen_tokens.insert(token.clone())
        }) {
            return Err(GenericResourceError::InvalidResponse);
        }
        let remaining = snapshot.metadata.remaining_item_count.unwrap_or(0);
        if remaining < 0 {
            return Err(GenericResourceError::InvalidResponse);
        }
        if remaining > 0 && token.is_none() {
            return Err(GenericResourceError::IncompleteList);
        }

        let typed_list = snapshot.kind == standard_kind;
        for raw_item in snapshot.items {
            let item = ObjectIdentity::deserialize(&raw_item)
                .map_err(|_| GenericResourceError::InvalidResponse)?;
            let object = summarize_scoped(item, api, namespace, any_namespace, typed_list)?;
            metadata_bytes += object.metadata_bytes();
            if metadata_bytes > MAX_METADATA_BYTES {
                return Err(GenericResourceError::IncompleteList);
            }
            let key = object_display_key(object.namespace.as_deref(), &object.name);
            display.insert(key, extract_display_meta(api, &raw_item));
            objects.push(object);
        }

        let Some(token) = token else {
            objects.sort_unstable_by(|left, right| {
                (&left.namespace, &left.name).cmp(&(&right.namespace, &right.name))
            });
            if objects
                .windows(2)
                .any(|pair| pair[0].namespace == pair[1].namespace && pair[0].name == pair[1].name)
            {
                return Err(GenericResourceError::InvalidResponse);
            }
            return Ok(ListSnapshot {
                objects,
                display,
                resource_version: resource_version.flatten(),
                metadata_bytes,
            });
        };
        params.continue_token = Some(token);
    }
    Err(GenericResourceError::IncompleteList)
}

pub(crate) async fn get(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<String, GenericResourceError> {
    let manifest = get_manifest(client, resource, selected).await?;
    manifest_yaml(&manifest).ok_or(GenericResourceError::Manifest)
}

pub(crate) async fn get_manifest(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<Value, GenericResourceError> {
    let (collection, namespace) = collection_scoped(client, resource, verbs::GET, false)?;
    if selected.namespace.as_deref() != namespace
        || !valid_name(&selected.name)
        || !valid_uid(selected.uid.as_deref())
    {
        return Err(GenericResourceError::InvalidSelection);
    }
    let request = collection
        .get(&selected.name, &GetParams::default())
        .map_err(|_| GenericResourceError::InvalidSelection)?;
    let manifest: Value = read(client, request, verbs::GET).await?;
    if !manifest.is_object() {
        return Err(GenericResourceError::InvalidResponse);
    }
    let identity = ObjectIdentity::deserialize(&manifest)
        .map_err(|_| GenericResourceError::InvalidResponse)?;
    if summarize_scoped(identity, &resource.api, namespace, false, false)? != *selected {
        return Err(GenericResourceError::InvalidResponse);
    }
    Ok(manifest)
}

fn collection_scoped<'a>(
    client: &'a Client,
    resource: &DiscoveredResource,
    verb: &'static str,
    all_namespaces: bool,
) -> Result<(Request, Option<&'a str>), GenericResourceError> {
    let namespace = match resource.scope {
        Scope::Cluster => None,
        Scope::Namespaced if all_namespaces => None,
        Scope::Namespaced => {
            let namespace = client.default_namespace();
            validate_namespace(namespace)?;
            Some(namespace)
        }
    };
    collection_for_namespace(client, resource, verb, namespace)
}

fn collection_for_namespace<'a>(
    _client: &Client,
    resource: &DiscoveredResource,
    verb: &'static str,
    namespace: Option<&'a str>,
) -> Result<(Request, Option<&'a str>), GenericResourceError> {
    let api = &resource.api;
    if is_secret(api) {
        return Err(GenericResourceError::SecretExcluded);
    }
    if !resource.read_verbs.contains(&verb) {
        return Err(GenericResourceError::UnsupportedVerb(verb));
    }
    let version_matches = if api.group.is_empty() {
        api.api_version == api.version
    } else {
        api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
    };
    if !(api.group.is_empty() || dns_subdomain(&api.group))
        || api.version.len() > 63
        || !dns_label(&api.version)
        || !dns_subdomain(&api.plural)
        || !valid_kind(&api.kind)
        || !version_matches
    {
        return Err(GenericResourceError::InvalidDescriptor);
    }
    Ok((
        Request::new(DynamicObject::url_path(api, namespace)),
        namespace,
    ))
}

fn summarize_scoped(
    item: ObjectIdentity,
    api: &ApiResource,
    namespace: Option<&str>,
    any_namespace: bool,
    typed_list: bool,
) -> Result<GenericObjectSummary, GenericResourceError> {
    let ObjectIdentity {
        api_version,
        kind,
        metadata,
    } = item;
    if api_version
        .as_deref()
        .map_or(typed_list, |version| version == api.api_version)
        && kind.as_deref().map_or(typed_list, |kind| kind == api.kind)
    {
        let name = metadata
            .name
            .filter(|name| valid_name(name))
            .ok_or(GenericResourceError::InvalidResponse)?;
        let declared_namespace = metadata.namespace.filter(|ns| !ns.is_empty());
        let namespace_ok = if any_namespace {
            declared_namespace
                .as_deref()
                .is_some_and(|ns| validate_namespace(ns).is_ok())
        } else {
            declared_namespace.as_deref() == namespace
        };
        if namespace_ok && valid_uid(metadata.uid.as_deref()) {
            return Ok(GenericObjectSummary {
                name,
                namespace: declared_namespace,
                uid: metadata.uid,
            });
        }
    }
    Err(GenericResourceError::InvalidResponse)
}

async fn read<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
    verb: &'static str,
) -> Result<T, GenericResourceError> {
    let (status, value) = request_json_with_status(client, request, "generic Kubernetes resources")
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => GenericResourceError::Forbidden(verb),
            ResourceListError::Api { status: 404, .. } => GenericResourceError::NotFound,
            ResourceListError::Api { status: 410, .. } if verb == verbs::LIST => {
                GenericResourceError::ListExpired
            }
            err => err.into(),
        })?;
    if status != http::StatusCode::OK {
        return Err(if verb == verbs::LIST {
            GenericResourceError::IncompleteList
        } else {
            GenericResourceError::InvalidResponse
        });
    }
    Ok(value)
}

fn is_secret(api: &ApiResource) -> bool {
    api.group.is_empty() && (api.plural == "secrets" || api.kind == "Secret")
}

fn valid_kind(kind: &str) -> bool {
    !kind.trim().is_empty() && kind.len() <= 253 && !kind.chars().any(char::is_control)
}

fn valid_name(name: &str) -> bool {
    name.len() <= 1024
        && !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&c))
}

fn valid_uid(uid: Option<&str>) -> bool {
    uid.is_none_or(|uid| {
        !uid.is_empty() && !uid.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response, StatusCode};
    use kube::{client::Body, core::GroupVersionKind};
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const WIDGETS: &str = "/apis/example.net/v1beta1/namespaces/team/widgets";
    const WIDGET: &str = "/apis/example.net/v1beta1/namespaces/team/widgets/alpha";
    const ROLES: &str = "/apis/rbac.authorization.k8s.io/v1/clusterroles";
    const ROLE: &str = "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:reader";

    fn fixture(responses: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        fixture_with_queries(responses.into_iter().map(|(path, status, body)| {
            let query = [WIDGETS, ROLES]
                .contains(&path)
                .then(|| "&limit=500".into());
            (path, query, status, body)
        }))
    }

    fn fixture_with_queries(
        responses: impl IntoIterator<Item = (&'static str, Option<String>, StatusCode, Value)>,
    ) -> Client {
        let mut responses = VecDeque::from_iter(responses);
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, query, status, body) =
                    responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), query.as_deref());
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn descriptor(
        group: &str,
        version: &str,
        kind: &str,
        plural: &str,
        scope: Scope,
    ) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource::from_gvk_with_plural(
                &GroupVersionKind::gvk(group, version, kind),
                plural,
            ),
            scope,
            read_verbs: vec![verbs::LIST, verbs::GET],
        }
    }

    fn widget() -> Value {
        json!({"apiVersion":"example.net/v1beta1","kind":"Widget",
            "metadata":{"name":"alpha","namespace":"team","uid":"uid-alpha"},
            "spec":{"customField":true}})
    }

    #[tokio::test]
    async fn reads_only_the_selected_resource_and_checks_identity() {
        let widgets = descriptor(
            "example.net",
            "v1beta1",
            "Widget",
            "widgets",
            Scope::Namespaced,
        );
        let roles = descriptor(
            "rbac.authorization.k8s.io",
            "v1",
            "ClusterRole",
            "clusterroles",
            Scope::Cluster,
        );
        let mut replacement = widget();
        replacement["metadata"]["uid"] = json!("uid-replacement");
        let client = fixture([
            (
                WIDGETS,
                StatusCode::OK,
                json!({"apiVersion":"example.net/v1beta1","kind":"WidgetCatalog",
                "items":[widget()]}),
            ),
            (WIDGET, StatusCode::OK, widget()),
            (WIDGET, StatusCode::OK, replacement),
            (
                ROLES,
                StatusCode::OK,
                json!({"apiVersion":"rbac.authorization.k8s.io/v1","kind":"ClusterRoleList",
                "items":[{"metadata":{"name":"system:reader","uid":"uid-role"}}]}),
            ),
            (
                ROLE,
                StatusCode::FORBIDDEN,
                json!({"message":"synthetic-secret"}),
            ),
        ]);
        let selected = list(&client, &widgets).await.unwrap().pop().unwrap();
        assert_eq!(
            selected,
            GenericObjectSummary {
                name: "alpha".into(),
                namespace: Some("team".into()),
                uid: Some("uid-alpha".into())
            }
        );
        assert!(
            get(&client, &widgets, &selected)
                .await
                .unwrap()
                .contains("customField: true")
        );
        assert!(matches!(
            get(&client, &widgets, &selected).await,
            Err(GenericResourceError::InvalidResponse)
        ));

        let role = list(&client, &roles).await.unwrap().pop().unwrap();
        assert_eq!(role.namespace, None);
        let error = get(&client, &roles, &role).await.unwrap_err();
        assert!(matches!(error, GenericResourceError::Forbidden(verbs::GET)));
        assert!(!error.to_string().contains("synthetic-secret"));
    }

    #[tokio::test]
    async fn refuses_secrets_invalid_routes_and_mismatched_lists() {
        let mut widgets = descriptor(
            "example.net",
            "v1beta1",
            "Widget",
            "widgets",
            Scope::Namespaced,
        );
        let secrets = descriptor("", "v1", "Secret", "secrets", Scope::Namespaced);
        let mut other = widget();
        other["metadata"]["namespace"] = json!("other");
        let client = fixture([
            (
                WIDGETS,
                StatusCode::OK,
                json!({"apiVersion":"example.net/v1beta1","kind":"WidgetList", "items":[other]}),
            ),
            (
                WIDGETS,
                StatusCode::OK,
                json!({"apiVersion":"example.net/v1beta1","kind":"WidgetList", "items":[],
                "metadata":{"remainingItemCount":1}}),
            ),
        ]);
        let unsafe_selection = GenericObjectSummary {
            name: "alpha?watch=1".into(),
            namespace: Some("team".into()),
            uid: None,
        };
        assert!(!is_browsable(&secrets));
        assert!(matches!(
            list(&client, &secrets).await,
            Err(GenericResourceError::SecretExcluded)
        ));
        assert!(matches!(
            get(&client, &secrets, &unsafe_selection).await,
            Err(GenericResourceError::SecretExcluded)
        ));
        for (group, version, plural) in [
            ("example.net/..", "v1beta1", "widgets"),
            ("example.net", "v1%2Fbeta1", "widgets"),
            ("example.net", "v1beta1", "widgets/status"),
        ] {
            let invalid = descriptor(group, version, "Widget", plural, Scope::Namespaced);
            assert!(matches!(
                list(&client, &invalid).await,
                Err(GenericResourceError::InvalidDescriptor)
            ));
        }
        let mut invalid = widgets.clone();
        invalid.api.api_version = "example.net/v1".into();
        assert!(matches!(
            list(&client, &invalid).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        assert!(matches!(
            get(&client, &widgets, &unsafe_selection).await,
            Err(GenericResourceError::InvalidSelection)
        ));
        widgets.read_verbs = vec![verbs::GET];
        assert!(matches!(
            list(&client, &widgets).await,
            Err(GenericResourceError::UnsupportedVerb(verbs::LIST))
        ));
        widgets.read_verbs.push(verbs::LIST);
        assert!(matches!(
            list(&client, &widgets).await,
            Err(GenericResourceError::InvalidResponse)
        ));
        assert!(matches!(
            list(&client, &widgets).await,
            Err(GenericResourceError::IncompleteList)
        ));
    }

    fn widget_page(version: Option<&str>, token: Option<&str>, items: Vec<Value>) -> Value {
        json!({
            "apiVersion": "example.net/v1beta1", "kind": "WidgetList",
            "metadata": {"resourceVersion": version, "continue": token},
            "items": items
        })
    }

    fn widgets() -> DiscoveredResource {
        descriptor(
            "example.net",
            "v1beta1",
            "Widget",
            "widgets",
            Scope::Namespaced,
        )
    }

    #[tokio::test]
    async fn follows_opaque_tokens_on_the_same_collection_and_sorts_the_complete_list() {
        let mut last_sorted = widget();
        last_sorted["metadata"]["name"] = json!("zeta");
        let client = fixture_with_queries([
            (
                WIDGETS,
                Some("&limit=500".into()),
                StatusCode::OK,
                widget_page(Some("112"), Some("opaque/+&= %?"), vec![last_sorted]),
            ),
            (
                WIDGETS,
                Some("&limit=500&continue=opaque%2F%2B%26%3D+%25%3F".into()),
                StatusCode::OK,
                widget_page(Some("112"), Some("last"), vec![]),
            ),
            (
                WIDGETS,
                Some("&limit=500&continue=last".into()),
                StatusCode::OK,
                widget_page(Some("112"), Some(""), vec![widget()]),
            ),
        ]);
        let objects = list(&client, &widgets()).await.unwrap();
        let names: Vec<_> = objects.iter().map(|object| object.name.as_str()).collect();
        assert_eq!(names, ["alpha", "zeta"]);
        assert!(
            objects
                .iter()
                .all(|object| object.namespace.as_deref() == Some("team"))
        );
    }

    #[tokio::test]
    async fn rejects_invalid_or_repeated_tokens_and_changed_snapshots() {
        for token in ["bad\ntoken", " ", &"x".repeat(MAX_TOKEN_BYTES + 1)] {
            let client = fixture([(
                WIDGETS,
                StatusCode::OK,
                widget_page(None, Some(token), vec![]),
            )]);
            assert!(matches!(
                list(&client, &widgets()).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }

        let mut changed_kind = widget_page(Some("112"), None, vec![]);
        changed_kind["kind"] = json!("WidgetCatalog");
        for next in [
            widget_page(Some("112"), Some("next"), vec![]),
            widget_page(Some("113"), None, vec![]),
            widget_page(None, None, vec![]),
            widget_page(Some("112"), None, vec![widget()]),
            changed_kind,
        ] {
            let client = fixture_with_queries([
                (
                    WIDGETS,
                    Some("&limit=500".into()),
                    StatusCode::OK,
                    widget_page(Some("112"), Some("next"), vec![widget()]),
                ),
                (
                    WIDGETS,
                    Some("&limit=500&continue=next".into()),
                    StatusCode::OK,
                    next,
                ),
            ]);
            assert!(matches!(
                list(&client, &widgets()).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }
    }

    #[tokio::test]
    async fn discards_earlier_pages_after_expiry_or_incomplete_responses() {
        let mut incomplete = widget_page(Some("112"), None, vec![]);
        incomplete["metadata"]["remainingItemCount"] = json!(1);
        for (status, next) in [
            (
                StatusCode::GONE,
                json!({"metadata": {"continue": "replacement-private-token"}}),
            ),
            (
                StatusCode::PARTIAL_CONTENT,
                widget_page(Some("112"), None, vec![]),
            ),
            (StatusCode::OK, incomplete),
        ] {
            let client = fixture_with_queries([
                (
                    WIDGETS,
                    Some("&limit=500".into()),
                    StatusCode::OK,
                    widget_page(Some("112"), Some("next"), vec![widget()]),
                ),
                (
                    WIDGETS,
                    Some("&limit=500&continue=next".into()),
                    status,
                    next,
                ),
            ]);
            let error = list(&client, &widgets()).await.unwrap_err();
            if status == StatusCode::GONE {
                assert!(matches!(error, GenericResourceError::ListExpired));
                assert!(!format!("{error:?} {error}").contains("replacement-private-token"));
            } else {
                assert!(matches!(error, GenericResourceError::IncompleteList));
            }
        }
    }

    #[tokio::test]
    async fn bounds_pages_items_and_metadata_across_the_list() {
        let query_for = |page| {
            Some(if page == 0 {
                "&limit=500".into()
            } else {
                format!("&limit=500&continue=page-{page}")
            })
        };
        let client = fixture_with_queries((0..MAX_PAGES).map(|page| {
            let next = format!("page-{}", page + 1);
            (
                WIDGETS,
                query_for(page),
                StatusCode::OK,
                widget_page(None, Some(&next), vec![]),
            )
        }));
        assert!(matches!(
            list(&client, &widgets()).await,
            Err(GenericResourceError::IncompleteList)
        ));

        let page_size = MAX_ITEMS as usize;
        let client = fixture_with_queries((0..=MAX_TOTAL_ITEMS / page_size).map(|page| {
            let next = format!("page-{}", page + 1);
            let start = page * page_size;
            let items = (start..(start + page_size).min(MAX_TOTAL_ITEMS + 1))
                .map(|index| json!({"metadata": {"name": format!("widget-{index}"), "namespace": "team"}}))
                .collect();
            (
                WIDGETS,
                query_for(page),
                StatusCode::OK,
                widget_page(None, Some(&next), items),
            )
        }));
        assert!(matches!(
            list(&client, &widgets()).await,
            Err(GenericResourceError::IncompleteList)
        ));

        let item = |name| {
            json!({"metadata": {
                "name": name, "namespace": "team", "uid": "x".repeat(MAX_METADATA_BYTES / 2)
            }})
        };
        let client = fixture_with_queries([
            (
                WIDGETS,
                query_for(0),
                StatusCode::OK,
                widget_page(None, Some("page-1"), vec![item("alpha")]),
            ),
            (
                WIDGETS,
                query_for(1),
                StatusCode::OK,
                widget_page(None, None, vec![item("beta")]),
            ),
        ]);
        assert!(matches!(
            list(&client, &widgets()).await,
            Err(GenericResourceError::IncompleteList)
        ));
    }
}
