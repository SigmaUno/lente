use std::{collections::HashSet, fmt, time::Duration};

use http_body_util::{BodyExt, LengthLimitError, Limited};
use k8s_openapi::{
    ListableResource,
    api::{
        apps::v1::Deployment,
        core::v1::{Event, Namespace, Service},
    },
    jiff::Timestamp,
    serde::de::DeserializeOwned,
};
use kube::{
    Client, Config,
    api::{ListParams, ObjectList, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    kubeconfig::{ExecTrustError, credential_refresh_error, has_credential_command},
    watch_stream::checked_version,
};

pub(crate) const MAX_ITEMS: u32 = 500;
pub(crate) const MAX_PAGES: usize = 10;
pub(crate) const MAX_TOTAL_ITEMS: usize = 2_000;
pub(crate) const MAX_TOKEN_BYTES: usize = 4 * 1024;
pub(crate) const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_EVENT_PAGES: usize = MAX_PAGES;
pub(crate) const MAX_EVENT_ITEMS: usize = MAX_TOTAL_ITEMS;
const MAX_EVENT_TOKEN_BYTES: usize = MAX_TOKEN_BYTES;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn validate_continue_token(token: &str, seen: &mut HashSet<String>) -> bool {
    token.len() <= MAX_TOKEN_BYTES
        && !token.trim().is_empty()
        && !token.chars().any(char::is_control)
        && seen.insert(token.to_owned())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentSummary {
    pub name: String,
    pub namespace: String,
    pub desired_replicas: i32,
    pub ready_replicas: i32,
    pub available_replicas: i32,
    pub conditions: Vec<String>,
    pub creation_timestamp: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceSummary {
    pub name: String,
    pub namespace: String,
    pub uid: Option<String>,
    pub service_type: String,
    pub cluster_ip: Option<String>,
    pub external_name: Option<String>,
    pub external_ips: Vec<String>,
    pub selector: Vec<(String, String)>,
    pub creation_timestamp: Option<String>,
    pub status: String,
    pub ports: Vec<ServicePortSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePortSummary {
    pub port: i32,
    pub protocol: String,
    pub node_port: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceSummary {
    pub name: String,
    pub phase: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct EventSummary {
    pub name: String,
    pub namespace: String,
    pub reason: String,
    pub event_type: String,
    pub object_name: String,
    pub object_kind: String,
    pub message: String,
    pub time: String,
}

impl fmt::Debug for EventSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSummary").finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum ResourceListError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("The configured proxy is unsupported. Check the proxy settings for this context.")]
    UnsupportedProxy,
    #[error("Could not configure the Kubernetes client. Check the server URL and TLS settings.")]
    ClientSetup,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error("The Kubernetes request for {0} timed out. Check cluster connectivity and retry.")]
    Timeout(&'static str),
    #[error("Could not reach the Kubernetes API. Check cluster connectivity and TLS settings.")]
    Connection,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to list {resource} {scope}."
    )]
    Forbidden {
        resource: &'static str,
        scope: &'static str,
    },
    #[error("The Kubernetes API could not find the {resource} endpoint. {help}")]
    NotFound {
        resource: &'static str,
        help: &'static str,
    },
    #[error("The Kubernetes API is rate limiting requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Kubernetes API returned HTTP {status} for {resource}.")]
    Api { resource: &'static str, status: u16 },
    #[error("The Kubernetes API returned an invalid response for {0}. Check the server URL.")]
    InvalidResponse(&'static str),
    #[error("The {0} response exceeded the browser's size limit.")]
    SnapshotTooLarge(&'static str),
    #[error("The {0} snapshot expired. Refresh to start a new list.")]
    SnapshotExpired(&'static str),
}

pub async fn list_deployments(config: Config) -> Result<Vec<DeploymentSummary>, ResourceListError> {
    deployments(&client(config)?).await
}

pub async fn list_services(config: Config) -> Result<Vec<ServiceSummary>, ResourceListError> {
    services(&client(config)?).await
}

pub async fn list_namespaces(config: Config) -> Result<Vec<NamespaceSummary>, ResourceListError> {
    namespaces(&client(config)?).await
}

pub async fn list_events(config: Config) -> Result<Vec<EventSummary>, ResourceListError> {
    events(&client(config)?).await
}

/// Explicitly list Events across namespaces within the browser's snapshot limits.
pub async fn list_events_all_namespaces(
    config: Config,
) -> Result<Vec<EventSummary>, ResourceListError> {
    events_all_namespaces(&client(config)?).await
}

pub(crate) fn client(mut config: Config) -> Result<Client, ResourceListError> {
    if has_credential_command(&config.auth_info) {
        return Err(ResourceListError::CredentialCommandRequiresApproval);
    }
    config.default_retry = false;
    Client::try_from(config).map_err(|err| match err {
        kube::Error::Auth(_) => ResourceListError::Credentials,
        kube::Error::ProxyProtocolUnsupported { .. }
        | kube::Error::ProxyProtocolDisabled { .. } => ResourceListError::UnsupportedProxy,
        _ => ResourceListError::ClientSetup,
    })
}

pub(crate) async fn deployments(
    client: &Client,
) -> Result<Vec<DeploymentSummary>, ResourceListError> {
    let items = list::<Deployment>(client, Some(client.default_namespace())).await?;
    Ok(items.into_iter().map(deployment_summary).collect())
}

pub(crate) fn deployment_summary(item: Deployment) -> DeploymentSummary {
    let status = item.status.unwrap_or_default();
    let conditions = status
        .conditions
        .unwrap_or_default()
        .into_iter()
        .filter(|cond| cond.status == "True")
        .map(|cond| cond.type_)
        .collect();
    let creation_timestamp = item.metadata.creation_timestamp.map(|ts| ts.0.to_string());
    DeploymentSummary {
        name: item.metadata.name.unwrap_or_default(),
        namespace: item.metadata.namespace.unwrap_or_default(),
        desired_replicas: item.spec.and_then(|spec| spec.replicas).unwrap_or(1),
        ready_replicas: status.ready_replicas.unwrap_or_default(),
        available_replicas: status.available_replicas.unwrap_or_default(),
        conditions,
        creation_timestamp,
    }
}

pub(crate) async fn services(client: &Client) -> Result<Vec<ServiceSummary>, ResourceListError> {
    services_in_namespace(client, client.default_namespace()).await
}

pub(crate) async fn services_in_namespace(
    client: &Client,
    namespace: &str,
) -> Result<Vec<ServiceSummary>, ResourceListError> {
    let items = list::<Service>(client, Some(namespace)).await?;
    Ok(items.into_iter().map(service_summary).collect())
}

pub(crate) fn service_summary(item: Service) -> ServiceSummary {
    let spec = item.spec.unwrap_or_default();
    let service_type = spec.type_.unwrap_or_else(|| "ClusterIP".into());
    let mut external_ips: Vec<String> = spec.external_ips.unwrap_or_default();
    if let Some(ingress) = item
        .status
        .and_then(|status| status.load_balancer)
        .and_then(|lb| lb.ingress)
    {
        for entry in ingress {
            if let Some(ip) = entry.ip.filter(|s| !s.is_empty()) {
                if !external_ips.contains(&ip) {
                    external_ips.push(ip);
                }
            } else if let Some(host) = entry.hostname.filter(|s| !s.is_empty())
                && !external_ips.contains(&host)
            {
                external_ips.push(host);
            }
        }
    }
    let mut selector: Vec<(String, String)> =
        spec.selector.unwrap_or_default().into_iter().collect();
    selector.sort();
    let status = if service_type == "LoadBalancer" && external_ips.is_empty() {
        "Pending".into()
    } else {
        "Active".into()
    };
    let creation_timestamp = item.metadata.creation_timestamp.map(|ts| ts.0.to_string());
    ServiceSummary {
        name: item.metadata.name.unwrap_or_default(),
        namespace: item.metadata.namespace.unwrap_or_default(),
        uid: item.metadata.uid,
        service_type,
        cluster_ip: spec.cluster_ip.filter(|ip| !ip.is_empty()),
        external_name: spec.external_name,
        external_ips,
        selector,
        creation_timestamp,
        status,
        ports: spec
            .ports
            .unwrap_or_default()
            .into_iter()
            .map(|port| ServicePortSummary {
                port: port.port,
                protocol: port.protocol.unwrap_or_else(|| "TCP".into()),
                node_port: port.node_port,
            })
            .collect(),
    }
}

pub(crate) async fn namespaces(
    client: &Client,
) -> Result<Vec<NamespaceSummary>, ResourceListError> {
    let items = list::<Namespace>(client, None).await?;
    Ok(items.into_iter().map(namespace_summary).collect())
}

pub(crate) fn namespace_summary(item: Namespace) -> NamespaceSummary {
    NamespaceSummary {
        name: item.metadata.name.unwrap_or_default(),
        phase: item
            .status
            .and_then(|status| status.phase)
            .unwrap_or_else(|| "Unknown".into()),
    }
}

pub(crate) async fn events(client: &Client) -> Result<Vec<EventSummary>, ResourceListError> {
    let items = list::<Event>(client, Some(client.default_namespace())).await?;
    Ok(summarize_events(items))
}

pub(crate) async fn events_all_namespaces(
    client: &Client,
) -> Result<Vec<EventSummary>, ResourceListError> {
    events_all_snapshot(client)
        .await
        .map(|(items, _)| summarize_events(items))
}

async fn events_all_snapshot(client: &Client) -> Result<(Vec<Event>, String), ResourceListError> {
    let mut params = ListParams::default();
    let mut resource_version = None;
    let mut tokens = HashSet::new();
    let mut identities = HashSet::new();
    let mut items = Vec::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;

    for _ in 0..MAX_EVENT_PAGES {
        let (status, page, bytes) = list_page::<Event>(client, None, params, remaining_bytes)
            .await
            .map_err(|error| match error {
                ResourceListError::Api { status: 410, .. } => {
                    ResourceListError::SnapshotExpired("events")
                }
                error => error,
            })?;
        let version = checked_version(page.metadata.resource_version)
            .ok_or(ResourceListError::InvalidResponse("events"))?;
        if &version != resource_version.get_or_insert_with(|| version.clone()) {
            return Err(ResourceListError::InvalidResponse("events"));
        }

        let token = page.metadata.continue_.filter(|token| !token.is_empty());
        let remaining = usize::try_from(page.metadata.remaining_item_count.unwrap_or(0))
            .map_err(|_| ResourceListError::InvalidResponse("events"))?;
        remaining_bytes -= bytes;
        let loaded = items.len() + page.items.len();
        if status != http::StatusCode::OK
            || page.items.len() > MAX_ITEMS as usize
            || loaded > MAX_EVENT_ITEMS
            || remaining > MAX_EVENT_ITEMS - loaded
            || (remaining > 0 && token.is_none())
        {
            return Err(ResourceListError::SnapshotTooLarge("events"));
        }
        for event in &page.items {
            let (Some(namespace), Some(name)) = (
                event.metadata.namespace.as_deref(),
                event.metadata.name.as_deref(),
            ) else {
                return Err(ResourceListError::InvalidResponse("events"));
            };
            if validate_namespace(namespace).is_err()
                || !dns_subdomain(name)
                || !identities.insert((namespace.to_owned(), name.to_owned()))
            {
                return Err(ResourceListError::InvalidResponse("events"));
            }
        }
        items.extend(page.items);

        let Some(token) = token else {
            return Ok((items, version));
        };
        if token.len() > MAX_EVENT_TOKEN_BYTES
            || token.trim().is_empty()
            || token.chars().any(char::is_control)
            || !tokens.insert(token.clone())
        {
            return Err(ResourceListError::InvalidResponse("events"));
        }
        if loaded == MAX_EVENT_ITEMS || remaining_bytes == 0 {
            return Err(ResourceListError::SnapshotTooLarge("events"));
        }
        params = ListParams {
            continue_token: Some(token),
            ..ListParams::default()
        };
    }
    Err(ResourceListError::SnapshotTooLarge("events"))
}

pub(crate) async fn event_watch_seed(
    client: &Client,
    namespace: Option<&str>,
) -> Result<(Vec<Event>, String), ResourceListError> {
    if namespace.is_none() {
        return events_all_snapshot(client).await;
    }
    let list = bounded_snapshot::<Event>(client, namespace, ListParams::default()).await?;
    let version = checked_version(list.metadata.resource_version)
        .ok_or(ResourceListError::InvalidResponse("events"))?;
    Ok((list.items, version))
}

fn summarize_events(items: Vec<Event>) -> Vec<EventSummary> {
    sort_event_summaries(items.into_iter().map(event_summary).collect())
}

pub(crate) fn event_summary(item: Event) -> (Option<Timestamp>, EventSummary) {
    let time = event_time(&item);
    (
        time,
        EventSummary {
            name: item.metadata.name.unwrap_or_default(),
            namespace: item.metadata.namespace.unwrap_or_default(),
            reason: item.reason.unwrap_or_default(),
            event_type: item.type_.unwrap_or_default(),
            object_name: item.involved_object.name.unwrap_or_default(),
            object_kind: item.involved_object.kind.unwrap_or_default(),
            message: item.message.unwrap_or_default(),
            time: time.map(|time| time.to_string()).unwrap_or_default(),
        },
    )
}

pub(crate) fn sort_event_summaries(
    mut events: Vec<(Option<Timestamp>, EventSummary)>,
) -> Vec<EventSummary> {
    events.sort_by(|(left_time, left), (right_time, right)| {
        right_time
            .cmp(left_time)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.namespace.cmp(&right.namespace))
    });
    events.into_iter().map(|(_, summary)| summary).collect()
}

pub(crate) fn event_time(event: &Event) -> Option<Timestamp> {
    event
        .series
        .as_ref()
        .and_then(|series| series.last_observed_time.as_ref().map(|time| time.0))
        .or(event.last_timestamp.as_ref().map(|time| time.0))
        .or(event.event_time.as_ref().map(|time| time.0))
        .or(event.first_timestamp.as_ref().map(|time| time.0))
        .or(event
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|time| time.0))
}

pub(crate) fn manifest_yaml(manifest: &Value) -> Option<String> {
    let mut buffer = ManifestBuffer(String::new());
    serde_saphyr::to_fmt_writer(&mut buffer, manifest).ok()?;
    Some(buffer.0)
}

struct ManifestBuffer(String);

impl fmt::Write for ManifestBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_MANIFEST_BYTES - self.0.len() {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

pub(crate) async fn list<K>(
    client: &Client,
    namespace: Option<&str>,
) -> Result<Vec<K>, ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    list_with_params(client, namespace, ListParams::default()).await
}

pub(crate) async fn list_with_params<K>(
    client: &Client,
    namespace: Option<&str>,
    params: ListParams,
) -> Result<Vec<K>, ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    let mut items = bounded_list::<K>(client, namespace, params).await?;
    if items.iter().any(|item| {
        let meta = item.meta();
        meta.name
            .as_deref()
            .is_none_or(|name| name.trim().is_empty() || name.chars().any(char::is_control))
            || meta.namespace.as_deref().filter(|ns| !ns.is_empty()) != namespace
    }) {
        return Err(ResourceListError::InvalidResponse(K::URL_PATH_SEGMENT));
    }
    items.sort_unstable_by(|left, right| left.meta().name.cmp(&right.meta().name));
    Ok(items)
}

pub(crate) async fn bounded_list<K>(
    client: &Client,
    namespace: Option<&str>,
    params: ListParams,
) -> Result<Vec<K>, ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    bounded_snapshot(client, namespace, params)
        .await
        .map(|snapshot| snapshot.items)
}

pub(crate) async fn bounded_snapshot<K>(
    client: &Client,
    namespace: Option<&str>,
    base_params: ListParams,
) -> Result<ObjectList<K>, ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    let resource = K::URL_PATH_SEGMENT;
    let mut params = base_params.clone();
    let mut resource_version: Option<Option<String>> = None;
    let mut tokens = HashSet::new();
    let mut remaining_bytes = MAX_RESPONSE_BYTES;
    let mut combined: Option<ObjectList<K>> = None;

    for _ in 0..MAX_PAGES {
        let (status, page, bytes) = list_page::<K>(client, namespace, params, remaining_bytes)
            .await
            .map_err(|error| match error {
                ResourceListError::Api { status: 410, .. } => {
                    ResourceListError::SnapshotExpired(resource)
                }
                error => error,
            })?;
        let token = page
            .metadata
            .continue_
            .clone()
            .filter(|token| !token.is_empty());
        let remaining = usize::try_from(page.metadata.remaining_item_count.unwrap_or(0))
            .map_err(|_| ResourceListError::InvalidResponse(resource))?;
        remaining_bytes -= bytes;

        let loaded = combined.as_ref().map_or(0, |list| list.items.len()) + page.items.len();
        if status != http::StatusCode::OK
            || page.items.len() > MAX_ITEMS as usize
            || loaded > MAX_TOTAL_ITEMS
            || remaining > MAX_TOTAL_ITEMS - loaded
            || (remaining > 0 && token.is_none())
        {
            return Err(ResourceListError::SnapshotTooLarge(resource));
        }

        let version = page
            .metadata
            .resource_version
            .clone()
            .filter(|version| !version.is_empty());
        if let Some(version) = &version
            && checked_version(Some(version.clone())).is_none()
        {
            return Err(ResourceListError::InvalidResponse(resource));
        }
        match &resource_version {
            None => resource_version = Some(version),
            Some(expected) if expected != &version => {
                return Err(ResourceListError::InvalidResponse(resource));
            }
            Some(_) => {}
        }

        match &mut combined {
            None => combined = Some(page),
            Some(list) => list.items.extend(page.items),
        }

        let Some(token) = token else {
            let mut list = combined.expect("at least one page loaded");
            list.metadata.continue_ = None;
            list.metadata.remaining_item_count = None;
            return Ok(list);
        };
        if !validate_continue_token(&token, &mut tokens) {
            return Err(ResourceListError::InvalidResponse(resource));
        }
        if loaded == MAX_TOTAL_ITEMS || remaining_bytes == 0 {
            return Err(ResourceListError::SnapshotTooLarge(resource));
        }
        params = ListParams {
            continue_token: Some(token),
            ..base_params.clone()
        };
    }
    Err(ResourceListError::SnapshotTooLarge(resource))
}

async fn list_page<K>(
    client: &Client,
    namespace: Option<&str>,
    params: ListParams,
    byte_limit: usize,
) -> Result<(http::StatusCode, ObjectList<K>, usize), ResourceListError>
where
    K: Resource<DynamicType = ()> + ListableResource + DeserializeOwned + Clone,
{
    let resource = K::URL_PATH_SEGMENT;
    if let Some(namespace) = namespace {
        validate_namespace(namespace)?;
    }
    let request = Request::new(K::url_path(&(), namespace))
        .list(&params.limit(MAX_ITEMS))
        .map_err(|_| ResourceListError::ClientSetup)?;
    let (status, bytes) = request_body_with_limit(client, request, resource, None, byte_limit)
        .await
        .map_err(|err| match err {
            ResourceListError::Api { status: 403, .. } => ResourceListError::Forbidden {
                resource,
                scope: if namespace.is_some() {
                    "in the selected namespace"
                } else {
                    "at cluster scope"
                },
            },
            ResourceListError::Api { status: 404, .. } => ResourceListError::NotFound {
                resource,
                help: if namespace.is_some() {
                    "Check that the selected namespace exists and that the cluster serves this API."
                } else {
                    "Check the selected cluster's server URL."
                },
            },
            err => err,
        })?;
    let snapshot: ObjectList<K> = serde_json::from_slice(bytes.as_ref())
        .map_err(|_| ResourceListError::InvalidResponse(resource))?;
    if snapshot.types.kind != K::LIST_KIND || snapshot.types.api_version != K::API_VERSION {
        return Err(ResourceListError::InvalidResponse(resource));
    }
    Ok((status, snapshot, bytes.as_ref().len()))
}

pub fn valid_resource_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 1024
        && !uid.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub(crate) fn validate_namespace(namespace: &str) -> Result<(), ResourceListError> {
    if namespace.len() > 63 || !dns_label(namespace) {
        return Err(ResourceListError::InvalidNamespace);
    }
    Ok(())
}

pub(crate) fn dns_label(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub(crate) fn dns_subdomain(value: &str) -> bool {
    value.len() <= 253 && value.split('.').all(dns_label)
}

pub(crate) async fn request_json<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
    resource: &'static str,
) -> Result<T, ResourceListError> {
    request_json_with_status(client, request, resource)
        .await
        .map(|(_, value)| value)
}

pub(crate) async fn request_json_with_status<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
    resource: &'static str,
) -> Result<(http::StatusCode, T), ResourceListError> {
    let (status, bytes) = request_body_with_status(client, request, resource, None).await?;
    serde_json::from_slice(bytes.as_ref())
        .map(|value| (status, value))
        .map_err(|_| ResourceListError::InvalidResponse(resource))
}

pub(crate) async fn request_body_with_status(
    client: &Client,
    request: http::Request<Vec<u8>>,
    resource: &'static str,
    inspect_status: Option<http::StatusCode>,
) -> Result<(http::StatusCode, impl AsRef<[u8]>), ResourceListError> {
    request_body_with_limit(
        client,
        request,
        resource,
        inspect_status,
        MAX_RESPONSE_BYTES,
    )
    .await
}

pub(crate) async fn request_body_with_limit(
    client: &Client,
    request: http::Request<Vec<u8>>,
    resource: &'static str,
    inspect_status: Option<http::StatusCode>,
    byte_limit: usize,
) -> Result<(http::StatusCode, impl AsRef<[u8]>), ResourceListError> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = client
            .send(request.map(Into::into))
            .await
            .map_err(|err| match err {
                kube::Error::Auth(_) => ResourceListError::Credentials,
                err => credential_refresh_error(&err).map_or(
                    ResourceListError::Connection,
                    ResourceListError::CredentialRefresh,
                ),
            })?;
        let status = response.status();
        if !status.is_success() && inspect_status != Some(status) {
            return Err(match status.as_u16() {
                401 => ResourceListError::Unauthorized,
                429 => ResourceListError::RateLimited,
                status => ResourceListError::Api { resource, status },
            });
        }
        Limited::new(response.into_body(), byte_limit)
            .collect()
            .await
            .map(|body| (status, body.to_bytes()))
            .map_err(|err| {
                if err.is::<LengthLimitError>() {
                    ResourceListError::SnapshotTooLarge(resource)
                } else {
                    ResourceListError::Connection
                }
            })
    })
    .await
    .map_err(|_| ResourceListError::Timeout(resource))?
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const DEPLOYMENTS: &str = "/apis/apps/v1/namespaces/team/deployments";
    const SERVICES: &str = "/api/v1/namespaces/team/services";
    const NAMESPACES: &str = "/api/v1/namespaces";
    const EVENTS: &str = "/api/v1/namespaces/team/events";
    const ALL_EVENTS: &str = "/api/v1/events";

    fn fixture(namespace: &str, path: &'static str, status: StatusCode, body: Vec<u8>) -> Client {
        scripted_list(namespace, path, [("&limit=500".into(), status, body)])
    }

    fn scripted_list(
        namespace: &str,
        path: &'static str,
        pages: impl IntoIterator<Item = (String, StatusCode, Vec<u8>)>,
    ) -> Client {
        let mut pages = VecDeque::from_iter(pages);
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (query, status, body) = pages.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), Some(query.as_str()));
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(body))
                        .unwrap(),
                ))
            }),
            namespace,
        )
    }

    fn event_page(
        query: &str,
        version: Option<&str>,
        token: Option<&str>,
        items: Vec<Value>,
    ) -> (String, StatusCode, Vec<u8>) {
        (
            query.into(),
            StatusCode::OK,
            serde_json::to_vec(&json!({
                "apiVersion": "v1", "kind":"EventList", "items": items,
                "metadata": {"resourceVersion": version, "continue": token},
            }))
            .unwrap(),
        )
    }

    fn event(name: &str, namespace: &str) -> Value {
        json!({"metadata":{"name":name, "namespace":namespace}, "involvedObject":{}})
    }

    #[tokio::test]
    async fn lists_namespace_events_newest_first_with_name_tiebreaks() {
        let client = fixture(
            "team",
            EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","items":[
                {"metadata":{"name":"no-time","namespace":"team"},"involvedObject":{}},
                {"metadata":{"name":"b-tie","namespace":"team"},"involvedObject":{},
                 "lastTimestamp":"2026-11-30T09:02:00Z"},
                {"metadata":{"name":"z-newest","namespace":"team"},
                 "involvedObject":{"name":"node-a","kind":"Node"},
                 "reason":"NodeNotReady","type":"Warning","message":"Node is not ready",
                 "lastTimestamp":"2026-11-30T09:00:00Z",
                 "series":{"count":2,"lastObservedTime":"2026-11-30T09:02:00.000001Z"}},
                {"metadata":{"name":"earliest","namespace":"team","creationTimestamp":"2026-11-30T09:01:00Z"},
                 "involvedObject":{}},
                {"metadata":{"name":"a-tie","namespace":"team"},"involvedObject":{},
                 "eventTime":"2026-11-30T10:02:00+01:00"}
            ]}"#.to_vec(),
        );
        let result = events(&client).await.unwrap();
        let timeline: Vec<_> = result
            .iter()
            .map(|item| (item.name.as_str(), item.time.as_str()))
            .collect();
        assert_eq!(
            timeline,
            [
                ("z-newest", "2026-11-30T09:02:00.000001Z"),
                ("a-tie", "2026-11-30T09:02:00Z"),
                ("b-tie", "2026-11-30T09:02:00Z"),
                ("earliest", "2026-11-30T09:01:00Z"),
                ("no-time", ""),
            ]
        );
        assert_eq!(
            result[0],
            EventSummary {
                name: "z-newest".into(),
                namespace: "team".into(),
                reason: "NodeNotReady".into(),
                event_type: "Warning".into(),
                object_name: "node-a".into(),
                object_kind: "Node".into(),
                message: "Node is not ready".into(),
                time: "2026-11-30T09:02:00.000001Z".into(),
            }
        );

        let client = fixture(
            "team",
            EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","items":[
                {"metadata":{"name":"out-of-scope","namespace":"other"},"involvedObject":{"namespace":"team"}}
            ]}"#.to_vec(),
        );
        assert!(matches!(
            events(&client).await,
            Err(ResourceListError::InvalidResponse("events"))
        ));
    }

    #[tokio::test]
    async fn explicitly_lists_all_namespaces_using_existing_event_summaries() {
        let client = fixture(
            "team",
            ALL_EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","metadata":{"resourceVersion":"1"},"items":[
                {"metadata":{"name":"same-event","namespace":"team"},"involvedObject":{}},
                {"metadata":{"name":"same-event","namespace":"other"},"involvedObject":{}},
                {"metadata":{"name":"latest","namespace":"kube-system",
                             "annotations":{"fixture/private":"excluded"}},
                 "involvedObject":{"name":"node-a","kind":"Node"},
                 "reason":"NodeNotReady","type":"Warning","message":"Node is not ready",
                 "eventTime":"2026-11-30T10:02:00Z"}
            ]}"#
            .to_vec(),
        );
        let events = events_all_namespaces(&client).await.unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| (event.namespace.as_str(), event.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("kube-system", "latest"),
                ("other", "same-event"),
                ("team", "same-event")
            ]
        );
        assert_eq!(
            events[0],
            EventSummary {
                name: "latest".into(),
                namespace: "kube-system".into(),
                reason: "NodeNotReady".into(),
                event_type: "Warning".into(),
                object_name: "node-a".into(),
                object_kind: "Node".into(),
                message: "Node is not ready".into(),
                time: "2026-11-30T10:02:00Z".into(),
            }
        );
    }

    #[tokio::test]
    async fn rejects_bad_event_identities_across_namespaces() {
        let event = |metadata| json!({"metadata": metadata, "involvedObject":{}});
        let duplicate = event(json!({"name":"same","namespace":"team"}));
        for items in [
            vec![event(json!({"name":"missing-namespace"}))],
            vec![event(json!({"name":"different","namespace":"team/other"}))],
            vec![event(json!({"name":"bad/name","namespace":"team"}))],
            vec![duplicate.clone(), duplicate],
            vec![
                json!({"apiVersion":"v1","kind":"Secret","metadata":{"name":"secret","namespace":"team"}}),
            ],
        ] {
            let client = fixture(
                "team",
                ALL_EVENTS,
                StatusCode::OK,
                json!({"apiVersion":"v1","kind":"EventList","metadata":{"resourceVersion":"1"},"items":items})
                    .to_string()
                    .into_bytes(),
            );
            assert!(matches!(
                events_all_namespaces(&client).await,
                Err(ResourceListError::InvalidResponse("events"))
            ));
        }
    }

    #[tokio::test]
    async fn all_namespace_events_distinguish_denial_empty_and_incomplete_results() {
        let denied = fixture(
            "team",
            ALL_EVENTS,
            StatusCode::FORBIDDEN,
            b"fixture-private".to_vec(),
        );
        let error = events_all_namespaces(&denied).await.unwrap_err();
        assert!(matches!(
            error,
            ResourceListError::Forbidden {
                resource: "events",
                scope: "at cluster scope"
            }
        ));
        assert!(!error.to_string().contains("fixture-private"));

        let empty = fixture(
            "team",
            ALL_EVENTS,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","metadata":{"resourceVersion":"1"},"items":[]}"#.to_vec(),
        );
        assert!(events_all_namespaces(&empty).await.unwrap().is_empty());

        let incomplete = fixture("team", ALL_EVENTS, StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"EventList","metadata":{"resourceVersion":"1","remainingItemCount":1},"items":[]}"#.to_vec());
        assert!(matches!(
            events_all_namespaces(&incomplete).await,
            Err(ResourceListError::SnapshotTooLarge("events"))
        ));
    }

    #[tokio::test]
    async fn collects_over_one_page_of_events_and_sorts_the_complete_snapshot() {
        let first = (0..MAX_ITEMS)
            .map(|index| event(&format!("event-{index:03}"), "team"))
            .collect();
        let mut newest = event("latest", "kube-system");
        newest["lastTimestamp"] = json!("2026-11-30T10:02:00Z");
        let client = scripted_list(
            "team",
            ALL_EVENTS,
            [
                event_page("&limit=500", Some("12"), Some("a+b/="), first),
                event_page(
                    "&limit=500&continue=a%2Bb%2F%3D",
                    Some("12"),
                    None,
                    vec![event("event-000", "other"), newest],
                ),
            ],
        );
        let rows = events_all_namespaces(&client).await.unwrap();
        assert_eq!(rows.len(), MAX_ITEMS as usize + 2);
        assert_eq!(rows[0].name, "latest");
        assert_eq!(
            (&*rows[1].namespace, &*rows[1].name),
            ("other", "event-000")
        );
        assert_eq!((&*rows[2].namespace, &*rows[2].name), ("team", "event-000"));
    }

    #[tokio::test]
    async fn discards_prior_pages_on_version_identity_token_or_expiry_errors() {
        let continue_query = "&limit=500&continue=next";
        for second in [
            event_page(continue_query, None, None, vec![]),
            event_page(continue_query, Some("13"), None, vec![]),
            event_page(continue_query, Some("12"), Some("next"), vec![]),
            event_page(continue_query, Some("12"), Some(" "), vec![]),
            event_page(
                continue_query,
                Some("12"),
                None,
                vec![event("first", "team")],
            ),
        ] {
            let client = scripted_list(
                "team",
                ALL_EVENTS,
                [
                    event_page(
                        "&limit=500",
                        Some("12"),
                        Some("next"),
                        vec![event("first", "team")],
                    ),
                    second,
                ],
            );
            assert!(matches!(
                events_all_namespaces(&client).await,
                Err(ResourceListError::InvalidResponse("events"))
            ));
        }

        let client = scripted_list(
            "team",
            ALL_EVENTS,
            [
                event_page(
                    "&limit=500",
                    Some("12"),
                    Some("next"),
                    vec![event("first", "team")],
                ),
                (
                    continue_query.into(),
                    StatusCode::GONE,
                    b"private replacement token".to_vec(),
                ),
            ],
        );
        let error = events_all_namespaces(&client).await.unwrap_err();
        assert!(matches!(
            error,
            ResourceListError::SnapshotExpired("events")
        ));
        assert!(!error.to_string().contains("private replacement token"));
    }

    #[tokio::test]
    async fn rejects_event_page_count_item_and_cumulative_byte_overflow() {
        let pages = (0..MAX_EVENT_PAGES).map(|page| {
            let query = if page == 0 {
                "&limit=500".into()
            } else {
                format!("&limit=500&continue=page-{page}")
            };
            event_page(
                &query,
                Some("12"),
                Some(&format!("page-{}", page + 1)),
                vec![],
            )
        });
        let client = scripted_list("team", ALL_EVENTS, pages);
        assert!(matches!(
            events_all_namespaces(&client).await,
            Err(ResourceListError::SnapshotTooLarge("events"))
        ));

        let pages = (0..MAX_EVENT_ITEMS.div_ceil(MAX_ITEMS as usize)).map(|page| {
            let query = if page == 0 {
                "&limit=500".into()
            } else {
                format!("&limit=500&continue=page-{page}")
            };
            let items = (0..MAX_ITEMS)
                .map(|item| event(&format!("page-{page}-{item}"), "team"))
                .collect();
            event_page(
                &query,
                Some("12"),
                Some(&format!("page-{}", page + 1)),
                items,
            )
        });
        let client = scripted_list("team", ALL_EVENTS, pages);
        assert!(matches!(
            events_all_namespaces(&client).await,
            Err(ResourceListError::SnapshotTooLarge("events"))
        ));

        let padded = |query, token| {
            let mut page = event_page(query, Some("12"), token, vec![]);
            page.2.resize(MAX_RESPONSE_BYTES / 2 + 1, b' ');
            page
        };
        let client = scripted_list(
            "team",
            ALL_EVENTS,
            [
                padded("&limit=500", Some("next")),
                padded("&limit=500&continue=next", None),
            ],
        );
        assert!(matches!(
            events_all_namespaces(&client).await,
            Err(ResourceListError::SnapshotTooLarge("events"))
        ));

        let namespaced = scripted_list(
            "team",
            EVENTS,
            [
                event_page(
                    "&limit=500",
                    Some("12"),
                    Some("next"),
                    vec![event("first", "team")],
                ),
                event_page(
                    "&limit=500&continue=next",
                    Some("12"),
                    None,
                    vec![event("second", "team")],
                ),
            ],
        );
        let paginated = events(&namespaced).await.unwrap();
        assert_eq!(paginated.len(), 2);

        let truncated = scripted_list(
            "team",
            EVENTS,
            [(
                "&limit=500".into(),
                StatusCode::OK,
                json!({
                    "apiVersion": "v1",
                    "kind": "EventList",
                    "metadata": {"resourceVersion": "12", "remainingItemCount": 1},
                    "items": [event("first", "team")]
                })
                .to_string()
                .into_bytes(),
            )],
        );
        assert!(matches!(
            events(&truncated).await,
            Err(ResourceListError::SnapshotTooLarge("events"))
        ));
    }

    #[tokio::test]
    async fn summarizes_typed_resources_using_their_correct_scopes() {
        let client = fixture(
            "team",
            DEPLOYMENTS,
            StatusCode::OK,
            json!({
                "apiVersion": "apps/v1", "kind": "DeploymentList", "items": [
                    {"metadata": {"name": "web", "namespace": "team"},
                     "spec": {"replicas": 3, "selector": {}, "template": {}},
                     "status": {"readyReplicas": 2, "availableReplicas": 1}},
                    {"metadata": {"name": "api", "namespace": "team"},
                     "spec": {"replicas": 0, "selector": {}, "template": {}}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = deployments(&client).await.unwrap();
        assert_eq!(
            result
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["api", "web"]
        );
        assert_eq!(result[0].desired_replicas, 0);
        assert_eq!(
            result[1],
            DeploymentSummary {
                name: "web".into(),
                namespace: "team".into(),
                desired_replicas: 3,
                ready_replicas: 2,
                available_replicas: 1,
                ..Default::default()
            }
        );

        let client = fixture(
            "team",
            SERVICES,
            StatusCode::OK,
            json!({
                "apiVersion": "v1", "kind": "ServiceList", "items": [
                    {"metadata": {"name": "db", "namespace": "team", "uid": "uid-db"},
                     "spec": {"clusterIP": "None", "ports": [{"port": 5432}]}},
                    {"metadata": {"name": "remote", "namespace": "team"},
                     "spec": {"type": "ExternalName", "externalName": "remote.example"}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = services(&client).await.unwrap();
        assert_eq!(
            result[0],
            ServiceSummary {
                name: "db".into(),
                namespace: "team".into(),
                uid: Some("uid-db".into()),
                service_type: "ClusterIP".into(),
                cluster_ip: Some("None".into()),
                external_name: None,
                status: "Active".into(),
                ports: vec![ServicePortSummary {
                    port: 5432,
                    protocol: "TCP".into(),
                    node_port: None
                }],
                ..Default::default()
            }
        );
        assert_eq!(result[1].service_type, "ExternalName");
        assert_eq!(result[1].external_name.as_deref(), Some("remote.example"));

        let client = fixture(
            "ignored/namespace",
            NAMESPACES,
            StatusCode::OK,
            json!({
                "apiVersion": "v1", "kind": "NamespaceList", "items": [
                    {"metadata": {"name": "team"}, "status": {"phase": "Terminating"}},
                    {"metadata": {"name": "default"}, "status": {"phase": "Active"}},
                ]
            })
            .to_string()
            .into_bytes(),
        );
        let result = namespaces(&client).await.unwrap();
        assert_eq!(
            result,
            [
                NamespaceSummary {
                    name: "default".into(),
                    phase: "Active".into()
                },
                NamespaceSummary {
                    name: "team".into(),
                    phase: "Terminating".into()
                },
            ]
        );
        assert!(matches!(
            services(&client).await,
            Err(ResourceListError::InvalidNamespace)
        ));
    }

    #[tokio::test]
    async fn distinguishes_denied_absent_and_empty_lists() {
        let private = b"synthetic-secret".to_vec();
        let client = fixture("team", NAMESPACES, StatusCode::FORBIDDEN, private.clone());
        let err = namespaces(&client).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceListError::Forbidden {
                resource: "namespaces",
                ..
            }
        ));
        assert!(
            err.to_string()
                .contains("permission to list namespaces at cluster scope")
        );
        assert!(!format!("{err:?} {err}").contains("synthetic-secret"));

        let client = fixture("team", SERVICES, StatusCode::NOT_FOUND, private);
        let err = services(&client).await.unwrap_err();
        assert!(matches!(
            err,
            ResourceListError::NotFound {
                resource: "services",
                ..
            }
        ));
        assert!(err.to_string().contains("selected namespace exists"));
        assert!(!format!("{err:?} {err}").contains("synthetic-secret"));

        let client = fixture(
            "team",
            SERVICES,
            StatusCode::OK,
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[]}"#.to_vec(),
        );
        assert!(services(&client).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_incomplete_oversized_and_mismatched_lists() {
        let item = json!({"metadata": {"name": "app", "namespace": "team"}});
        for body in [
            vec![b' '; MAX_RESPONSE_BYTES + 1],
            json!({"apiVersion": "v1", "kind": "ServiceList", "metadata": {"remainingItemCount": 1}, "items": []}).to_string().into_bytes(),
            json!({"apiVersion": "v1", "kind": "ServiceList", "items": vec![item; MAX_ITEMS as usize + 1]}).to_string().into_bytes(),
        ] {
            let client = fixture("team", SERVICES, StatusCode::OK, body);
            assert!(matches!(services(&client).await, Err(ResourceListError::SnapshotTooLarge("services"))));
        }
        for body in [
            br#"{"apiVersion":"v1","kind":"PodList","items":[]}"#.as_slice(),
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[{"metadata":{"name":"app","namespace":"other"}}]}"#,
            br#"{"apiVersion":"v1","kind":"ServiceList","items":[{"metadata":{"namespace":"team"}}]}"#,
        ] {
            let client = fixture("team", SERVICES, StatusCode::OK, body.to_vec());
            assert!(matches!(services(&client).await, Err(ResourceListError::InvalidResponse("services"))));
        }
    }

    #[tokio::test]
    async fn paginates_built_in_lists_within_bounds_and_checks_tokens() {
        let client = scripted_list(
            "team",
            SERVICES,
            [
                (
                    "&limit=500".into(),
                    StatusCode::OK,
                    json!({
                        "apiVersion": "v1",
                        "kind": "ServiceList",
                        "metadata": {"resourceVersion": "42", "continue": "page-2", "remainingItemCount": 1},
                        "items": [{"metadata": {"name": "zeta", "namespace": "team"}}]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                (
                    "&limit=500&continue=page-2".into(),
                    StatusCode::OK,
                    json!({
                        "apiVersion": "v1",
                        "kind": "ServiceList",
                        "metadata": {"resourceVersion": "42"},
                        "items": [{"metadata": {"name": "alpha", "namespace": "team"}}]
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ],
        );
        let list = services(&client).await.unwrap();
        assert_eq!(
            list.iter()
                .map(|service| service.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );

        let expired = scripted_list(
            "team",
            SERVICES,
            [
                (
                    "&limit=500".into(),
                    StatusCode::OK,
                    json!({
                        "apiVersion": "v1",
                        "kind": "ServiceList",
                        "metadata": {"resourceVersion": "42", "continue": "page-2"},
                        "items": [{"metadata": {"name": "zeta", "namespace": "team"}}]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                (
                    "&limit=500&continue=page-2".into(),
                    StatusCode::GONE,
                    br#"{"message":"expired"}"#.to_vec(),
                ),
            ],
        );
        assert!(matches!(
            services(&expired).await,
            Err(ResourceListError::SnapshotExpired("services"))
        ));

        let skewed = scripted_list(
            "team",
            SERVICES,
            [
                (
                    "&limit=500".into(),
                    StatusCode::OK,
                    json!({
                        "apiVersion": "v1",
                        "kind": "ServiceList",
                        "metadata": {"resourceVersion": "42", "continue": "page-2"},
                        "items": [{"metadata": {"name": "zeta", "namespace": "team"}}]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                (
                    "&limit=500&continue=page-2".into(),
                    StatusCode::OK,
                    json!({
                        "apiVersion": "v1",
                        "kind": "ServiceList",
                        "metadata": {"resourceVersion": "43"},
                        "items": [{"metadata": {"name": "alpha", "namespace": "team"}}]
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ],
        );
        assert!(matches!(
            services(&skewed).await,
            Err(ResourceListError::InvalidResponse("services"))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_stalled_requests() {
        let client = Client::new(
            service_fn(|_: Request<Body>| future::pending::<Result<Response<Body>, Infallible>>()),
            "team",
        );
        assert!(matches!(
            deployments(&client).await,
            Err(ResourceListError::Timeout("deployments"))
        ));
    }
}
