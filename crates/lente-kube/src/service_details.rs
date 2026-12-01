use std::fmt;

use k8s_openapi::{
    api::{
        core::v1::Service,
        discovery::v1::{EndpointConditions, EndpointPort, EndpointSlice},
    },
    serde::Deserialize,
};
use kube::{
    Client, Config,
    api::{GetParams, ListParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, ServiceSummary, client, dns_label, list_with_params, manifest_yaml,
    request_json, service_summary, validate_namespace,
};

const SERVICE_NAME_LABEL: &str = "kubernetes.io/service-name";

#[derive(Clone)]
pub struct ServiceDetails {
    pub summary: ServiceSummary,
    pub yaml: String,
    pub endpoint_slices: Vec<EndpointSliceSummary>,
    pub endpoint_slices_error: Option<String>,
}

impl fmt::Debug for ServiceDetails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceDetails").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EndpointSliceSummary {
    pub name: String,
    pub namespace: String,
    pub address_type: String,
    pub ports: Vec<EndpointPort>,
    pub endpoints: Vec<ServiceEndpoint>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServiceEndpoint {
    pub addresses: Vec<String>,
    pub conditions: EndpointConditions,
}

#[derive(Debug, Error)]
pub enum ServiceDetailsError {
    #[error("Select a valid Service with a UID in the active namespace. Refresh the Service list.")]
    InvalidSelection,
    #[error(
        "The Kubernetes API returned a Service that did not match the selected identity. Refresh the Service list."
    )]
    InvalidIdentity,
    #[error(
        "Permission denied. The selected credentials need permission to get services in this namespace."
    )]
    Forbidden,
    #[error("The selected Service was not found in this namespace. Refresh the Service list.")]
    NotFound,
    #[error("Could not render the Service manifest within its size limit.")]
    Manifest,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub async fn describe_service(
    config: Config,
    selected: &ServiceSummary,
) -> Result<ServiceDetails, ServiceDetailsError> {
    describe(&client(config)?, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    selected: &ServiceSummary,
) -> Result<ServiceDetails, ServiceDetailsError> {
    let namespace = client.default_namespace();
    validate_namespace(namespace)?;
    let name = selected.name.as_str();
    let uid = selected
        .uid
        .as_deref()
        .filter(|uid| !uid.is_empty() && !uid.chars().any(|c| c.is_whitespace() || c.is_control()))
        .ok_or(ServiceDetailsError::InvalidSelection)?;
    if selected.namespace != namespace || name.len() > 63 || !dns_label(name) {
        return Err(ServiceDetailsError::InvalidSelection);
    }
    let request = Request::new(Service::url_path(&(), Some(namespace)))
        .get(name, &GetParams::default())
        .map_err(|_| ServiceDetailsError::InvalidSelection)?;
    let manifest: Value =
        request_json(client, request, "services")
            .await
            .map_err(|err| match err {
                ResourceListError::Api { status: 403, .. } => ServiceDetailsError::Forbidden,
                ResourceListError::Api { status: 404, .. } => ServiceDetailsError::NotFound,
                err => err.into(),
            })?;
    let service = Service::deserialize(&manifest)
        .map_err(|_| ResourceListError::InvalidResponse("services"))?;
    if manifest["apiVersion"] != "v1"
        || manifest["kind"] != "Service"
        || service.metadata.name.as_deref() != Some(name)
        || service.metadata.namespace.as_deref() != Some(namespace)
        || service.metadata.uid.as_deref() != Some(uid)
    {
        return Err(ServiceDetailsError::InvalidIdentity);
    }
    let yaml = manifest_yaml(&manifest).ok_or(ServiceDetailsError::Manifest)?;
    let (endpoint_slices, endpoint_slices_error) =
        match related_slices(client, namespace, name, uid).await {
            Ok(slices) => (slices, None),
            Err(err) => (
                Vec::new(),
                Some(format!(
                    "Could not load EndpointSlices for this Service. {err}"
                )),
            ),
        };
    Ok(ServiceDetails {
        summary: service_summary(service),
        yaml,
        endpoint_slices,
        endpoint_slices_error,
    })
}

async fn related_slices(
    client: &Client,
    namespace: &str,
    name: &str,
    uid: &str,
) -> Result<Vec<EndpointSliceSummary>, ResourceListError> {
    let params = ListParams::default().labels(&format!("{SERVICE_NAME_LABEL}={name}"));
    let slices = list_with_params::<EndpointSlice>(client, Some(namespace), params).await?;
    Ok(slices
        .into_iter()
        .filter(|slice| {
            let metadata = &slice.metadata;
            let service_name = metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(SERVICE_NAME_LABEL));
            // Manually managed EndpointSlices can associate by label alone.
            service_name.is_some_and(|service_name| service_name == name)
                && metadata
                    .owner_references
                    .iter()
                    .flatten()
                    .filter(|owner| owner.kind == "Service")
                    .all(|owner| {
                        owner.api_version == "v1" && owner.name == name && owner.uid == uid
                    })
        })
        .map(|slice| EndpointSliceSummary {
            name: slice.metadata.name.unwrap_or_default(),
            namespace: slice.metadata.namespace.unwrap_or_default(),
            address_type: slice.address_type,
            ports: slice.ports.unwrap_or_default(),
            endpoints: slice
                .endpoints
                .into_iter()
                .map(|endpoint| ServiceEndpoint {
                    addresses: endpoint.addresses,
                    conditions: endpoint.conditions.unwrap_or_default(),
                })
                .collect(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const SERVICE_PATH: &str = "/api/v1/namespaces/team/services/web";
    const SLICES_PATH: &str = "/apis/discovery.k8s.io/v1/namespaces/team/endpointslices";
    const SERVICE_UID: &str = "service-current";

    fn fixture(responses: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut responses: VecDeque<_> = responses.into_iter().collect();
        Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (path, status, body) = responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(
                    request.uri().query(),
                    (path == SLICES_PATH)
                        .then_some("&labelSelector=kubernetes.io%2Fservice-name%3Dweb&limit=500"),
                );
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

    fn manifest() -> Value {
        json!({"apiVersion":"v1","kind":"Service",
            "metadata":{"name":"web","namespace":"team","uid":SERVICE_UID,
                "annotations":{"example.net/private":"fixture-private"}},
            "spec":{"clusterIP":"10.0.0.1","ports":[{"port":80,"targetPort":8080}],"futureField":true}})
    }

    fn selected() -> ServiceSummary {
        service_summary(Service::deserialize(manifest()).unwrap())
    }

    fn slice(name: &str, service: &str, owner_uid: Option<&str>) -> Value {
        let mut slice = json!({
            "metadata": {"name": name, "namespace":"team",
                "labels": {"kubernetes.io/service-name":service}},
            "addressType":"IPv4",
            "ports":[{"name":"http","port":8080,"protocol":"TCP"}],
            "endpoints":[{"addresses":["10.0.0.2"],"conditions":{"ready":true,"terminating":false}}]
        });
        if let Some(uid) = owner_uid {
            slice["metadata"]["ownerReferences"] =
                json!([{"apiVersion":"v1","kind":"Service","name":"web","uid":uid}]);
        }
        slice
    }

    fn slice_list(items: Vec<Value>) -> Value {
        json!({"apiVersion":"discovery.k8s.io/v1", "kind":"EndpointSliceList", "items":items})
    }

    #[tokio::test]
    async fn reads_service_yaml_and_only_its_labelled_current_or_managed_slices() {
        let client = fixture([
            (SERVICE_PATH, StatusCode::OK, manifest()),
            (
                SLICES_PATH,
                StatusCode::OK,
                slice_list(vec![
                    slice("stale-owner", "web", Some("service-previous")),
                    slice("manual", "web", None),
                    slice("wrong-label", "elsewhere", Some(SERVICE_UID)),
                    slice("current-owner", "web", Some(SERVICE_UID)),
                ]),
            ),
        ]);
        let details = describe(&client, &selected()).await.unwrap();
        assert_eq!(details.summary.uid.as_deref(), Some(SERVICE_UID));
        assert_eq!(details.summary.ports[0].port, 80);
        assert!(details.yaml.contains("futureField: true"));
        assert!(!format!("{details:?}").contains("fixture-private"));
        assert!(details.endpoint_slices_error.is_none());
        let slices = details.endpoint_slices;
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0].name, "current-owner");
        assert_eq!(slices[0].namespace, "team");
        assert_eq!(slices[0].address_type, "IPv4");
        assert_eq!(slices[0].ports[0].port, Some(8080));
        assert_eq!(slices[0].endpoints[0].addresses, ["10.0.0.2"]);
        assert_eq!(slices[0].endpoints[0].conditions.ready, Some(true));
        assert_eq!(slices[1].name, "manual");
    }

    #[tokio::test]
    async fn rejects_wrong_selection_or_changed_service_before_reading_slices() {
        let client = fixture([]);
        let mut target = selected();
        target.namespace = "other".into();
        assert!(matches!(
            describe(&client, &target).await,
            Err(ServiceDetailsError::InvalidSelection)
        ));
        let mut target = selected();
        target.uid = None;
        assert!(matches!(
            describe(&client, &target).await,
            Err(ServiceDetailsError::InvalidSelection)
        ));
        let mut target = selected();
        target.name = "web,other=1".into();
        assert!(matches!(
            describe(&client, &target).await,
            Err(ServiceDetailsError::InvalidSelection)
        ));

        for (field, value) in [
            ("uid", json!("service-recreated")),
            ("uid", Value::Null),
            ("name", json!("other")),
            ("namespace", json!("other")),
        ] {
            let mut body = manifest();
            body["metadata"][field] = value;
            let client = fixture([(SERVICE_PATH, StatusCode::OK, body)]);
            assert!(matches!(
                describe(&client, &selected()).await,
                Err(ServiceDetailsError::InvalidIdentity)
            ));
        }
    }

    #[tokio::test]
    async fn keeps_details_when_slices_are_denied_outside_scope_or_incomplete() {
        let mut other = slice("outside", "web", Some(SERVICE_UID));
        other["metadata"]["namespace"] = json!("other");
        let mut incomplete = slice_list(vec![slice("partial", "web", Some(SERVICE_UID))]);
        incomplete["metadata"] = json!({"continue":"private-continuation"});
        let mut omitted = slice_list(vec![]);
        omitted["metadata"] = json!({"remainingItemCount": 1});
        for (status, body, expected) in [
            (
                StatusCode::FORBIDDEN,
                json!({"message":"fixture-private"}),
                "list endpointslices",
            ),
            (
                StatusCode::OK,
                slice_list(vec![other]),
                "invalid response for endpointslices",
            ),
            (StatusCode::OK, incomplete, "size limit"),
            (StatusCode::OK, omitted, "size limit"),
            (
                StatusCode::PARTIAL_CONTENT,
                slice_list(vec![]),
                "size limit",
            ),
        ] {
            let client = fixture([
                (SERVICE_PATH, StatusCode::OK, manifest()),
                (SLICES_PATH, status, body),
            ]);
            let details = describe(&client, &selected()).await.unwrap();
            assert_eq!(details.summary.name, "web");
            assert!(details.yaml.contains("kind: Service"));
            assert!(details.endpoint_slices.is_empty());
            let error = details.endpoint_slices_error.unwrap();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("fixture-private"));
            assert!(!error.contains("private-continuation"));
        }
    }

    #[tokio::test]
    async fn reports_service_get_errors_and_bounds_yaml_before_reading_slices() {
        let client = fixture([
            (
                SERVICE_PATH,
                StatusCode::FORBIDDEN,
                json!({"message":"fixture-private"}),
            ),
            (
                SERVICE_PATH,
                StatusCode::NOT_FOUND,
                json!({"message":"fixture-private"}),
            ),
        ]);
        assert!(matches!(
            describe(&client, &selected()).await,
            Err(ServiceDetailsError::Forbidden)
        ));
        assert!(matches!(
            describe(&client, &selected()).await,
            Err(ServiceDetailsError::NotFound)
        ));
        let mut oversized = manifest();
        oversized["spec"]["futureField"] = json!("x".repeat(4 * 1024 * 1024));
        let client = fixture([(SERVICE_PATH, StatusCode::OK, oversized)]);
        assert!(matches!(
            describe(&client, &selected()).await,
            Err(ServiceDetailsError::Manifest)
        ));
    }
}
