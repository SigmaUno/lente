use k8s_openapi::{
    apimachinery::pkg::apis::meta::v1::Time,
    jiff::Timestamp,
    serde::{
        Deserialize,
        de::{DeserializeOwned, IgnoredAny},
    },
};
use kube::{Client, Config};
use serde_json::Value;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, valid_resource_uid},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraSummary {
    pub object: GenericObjectSummary,
    pub api_version: String,
    pub details: DraDetails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraDetails {
    ResourceClaim(ResourceClaimSummary),
    DeviceClass(Option<DeviceClassSummary>),
    ResourceClaimTemplate(Option<Vec<DeviceRequest>>),
    ResourceSlice(Option<ResourceSliceSummary>),
}

impl DraDetails {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ResourceClaim(_) => "ResourceClaim",
            Self::DeviceClass(_) => "DeviceClass",
            Self::ResourceClaimTemplate(_) => "ResourceClaimTemplate",
            Self::ResourceSlice(_) => "ResourceSlice",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceClaimSummary {
    pub requests: Option<Vec<DeviceRequest>>,
    pub status: Option<ClaimStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRequest {
    pub name: String,
    pub exactly: Option<DeviceTarget>,
    pub first_available: Option<Vec<DeviceAlternative>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct DeviceTarget {
    pub device_class_name: String,
    pub allocation_mode: Option<String>,
    pub count: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct DeviceAlternative {
    pub name: String,
    #[serde(flatten)]
    pub target: DeviceTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimStatus {
    pub allocation: Option<AllocationSummary>,
    pub reserved_for: Option<Vec<ClaimConsumer>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocationSummary {
    pub allocated_at: Option<Timestamp>,
    pub devices: Option<Vec<AllocatedDevice>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub struct AllocatedDevice {
    pub request: String,
    pub driver: String,
    pub pool: String,
    pub device: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct ClaimConsumer {
    pub api_group: Option<String>,
    pub resource: String,
    pub name: String,
    pub uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceClassSummary {
    pub extended_resource_name: Option<String>,
    pub selector_count: Option<usize>,
    pub opaque_drivers: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSliceSummary {
    pub driver: Option<String>,
    pub pool: Option<ResourcePoolSummary>,
    pub node_selector: Option<SliceNodeSelector>,
    pub device_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
pub struct ResourcePoolSummary {
    pub name: Option<String>,
    pub generation: Option<i64>,
    pub resource_slice_count: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceNodeSelector {
    pub term_count: Option<usize>,
}

pub async fn describe_dra(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<DraSummary, GenericResourceError> {
    describe(&client(config)?, resource, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<DraSummary, GenericResourceError> {
    let api = &resource.api;
    if !supports_dra_summary(resource) {
        return Err(GenericResourceError::InvalidDescriptor);
    }
    if !selected.uid.as_deref().is_some_and(valid_resource_uid) {
        return Err(GenericResourceError::InvalidSelection);
    }

    let manifest = get_manifest(client, resource, selected).await?;
    let spec = &manifest["spec"];
    let details = match api.kind.as_str() {
        "ResourceClaim" => {
            let requests = device_requests(optional_object::<ClaimSpec>(spec)?)?;
            let status = optional_object::<ClaimStatusFields>(&manifest["status"])?.map(|status| {
                ClaimStatus {
                    allocation: status.allocation.map(|allocation| AllocationSummary {
                        allocated_at: allocation.allocation_timestamp.map(|time| time.0),
                        devices: allocation.devices.and_then(|devices| devices.results),
                    }),
                    reserved_for: status.reserved_for,
                }
            });
            DraDetails::ResourceClaim(ResourceClaimSummary { requests, status })
        }
        "DeviceClass" => {
            let class = optional_object::<ClassSpec>(spec)?.map(|spec| DeviceClassSummary {
                extended_resource_name: spec.extended_resource_name,
                selector_count: spec.selectors.map(|selectors| selectors.len()),
                opaque_drivers: spec.config.map(|config| {
                    config
                        .into_iter()
                        .filter_map(|item| item.opaque.map(|opaque| opaque.driver))
                        .collect()
                }),
            });
            DraDetails::DeviceClass(class)
        }
        "ResourceClaimTemplate" => {
            let claim = optional_object::<TemplateSpec>(spec)?.and_then(|template| template.spec);
            DraDetails::ResourceClaimTemplate(device_requests(claim)?)
        }
        "ResourceSlice" => {
            let slice = optional_object::<SliceFields>(spec)?.map(|slice| ResourceSliceSummary {
                driver: slice.driver,
                pool: slice.pool,
                node_selector: slice.node_selector.map(|selector| SliceNodeSelector {
                    term_count: selector.node_selector_terms.map(|terms| terms.len()),
                }),
                device_count: slice.devices.map(|devices| devices.len()),
            });
            DraDetails::ResourceSlice(slice)
        }
        _ => return Err(GenericResourceError::InvalidDescriptor),
    };
    Ok(DraSummary {
        object: selected.clone(),
        api_version: api.api_version.clone(),
        details,
    })
}

pub fn supports_dra_summary(resource: &DiscoveredResource) -> bool {
    let api = &resource.api;
    api.group == "resource.k8s.io"
        && api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
        && matches!(
            (api.kind.as_str(), api.plural.as_str(), &resource.scope),
            ("ResourceClaim", "resourceclaims", Scope::Namespaced)
                | ("DeviceClass", "deviceclasses", Scope::Cluster)
                | (
                    "ResourceClaimTemplate",
                    "resourceclaimtemplates",
                    Scope::Namespaced
                )
                | ("ResourceSlice", "resourceslices", Scope::Cluster)
        )
}

fn device_requests(
    spec: Option<ClaimSpec>,
) -> Result<Option<Vec<DeviceRequest>>, GenericResourceError> {
    spec.and_then(|spec| spec.devices)
        .and_then(|devices| devices.requests)
        .map(|requests| requests.into_iter().map(DeviceRequest::try_from).collect())
        .transpose()
}

fn optional_object<T: DeserializeOwned>(value: &Value) -> Result<Option<T>, GenericResourceError> {
    if !value.is_null() && !value.is_object() {
        return Err(GenericResourceError::InvalidResponse);
    }
    Option::deserialize(value).map_err(|_| GenericResourceError::InvalidResponse)
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct ClaimSpec {
    devices: Option<ClaimDevices>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct TemplateSpec {
    spec: Option<ClaimSpec>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct SliceFields {
    driver: Option<String>,
    pool: Option<ResourcePoolSummary>,
    node_selector: Option<SliceNodeSelectorFields>,
    devices: Option<Vec<IgnoredAny>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct SliceNodeSelectorFields {
    node_selector_terms: Option<Vec<IgnoredAny>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct ClaimDevices {
    requests: Option<Vec<RequestFields>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct RequestFields {
    name: String,
    exactly: Option<DeviceTarget>,
    first_available: Option<Vec<DeviceAlternative>>,
    device_class_name: Option<String>,
    allocation_mode: Option<String>,
    count: Option<i64>,
}

impl TryFrom<RequestFields> for DeviceRequest {
    type Error = GenericResourceError;

    fn try_from(fields: RequestFields) -> Result<Self, Self::Error> {
        let exactly = match (fields.exactly, fields.device_class_name) {
            (Some(_), Some(_)) => return Err(GenericResourceError::InvalidResponse),
            (Some(target), None) => Some(target),
            (None, legacy_class) => legacy_class.map(|device_class_name| DeviceTarget {
                device_class_name,
                allocation_mode: fields.allocation_mode,
                count: fields.count,
            }),
        };
        if exactly.is_some()
            && fields
                .first_available
                .as_ref()
                .is_some_and(|targets| !targets.is_empty())
        {
            return Err(GenericResourceError::InvalidResponse);
        }
        Ok(Self {
            name: fields.name,
            exactly,
            first_available: fields.first_available,
        })
    }
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct ClaimStatusFields {
    allocation: Option<AllocationFields>,
    reserved_for: Option<Vec<ClaimConsumer>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct AllocationFields {
    allocation_timestamp: Option<Time>,
    devices: Option<AllocationDevices>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct AllocationDevices {
    results: Option<Vec<AllocatedDevice>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde", rename_all = "camelCase")]
struct ClassSpec {
    extended_resource_name: Option<String>,
    selectors: Option<Vec<IgnoredAny>>,
    config: Option<Vec<ClassConfiguration>>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct ClassConfiguration {
    opaque: Option<OpaqueDriver>,
}

#[derive(Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
struct OpaqueDriver {
    driver: String,
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http::{Method, Request, Response, StatusCode};
    use kube::{
        client::Body,
        discovery::{ApiResource, verbs},
    };
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    fn selected(scope: &Scope) -> GenericObjectSummary {
        GenericObjectSummary {
            name: "example".into(),
            namespace: (*scope == Scope::Namespaced).then(|| "team".into()),
            uid: Some("selected-uid".into()),
        }
    }

    fn descriptor(kind: &str, plural: &str, version: &str, scope: Scope) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                api_version: format!("resource.k8s.io/{version}"),
                group: "resource.k8s.io".into(),
                version: version.into(),
                kind: kind.into(),
                plural: plural.into(),
            },
            scope,
            read_verbs: vec![verbs::GET],
        }
    }

    fn manifest(resource: &DiscoveredResource) -> Value {
        let selected = selected(&resource.scope);
        json!({
            "apiVersion": resource.api.api_version,
            "kind": resource.api.kind,
            "metadata": {"name": selected.name, "namespace": selected.namespace, "uid": selected.uid}
        })
    }

    fn fixture(path: &'static str, mut response: Option<(StatusCode, Value)>) -> Client {
        Client::new(
            service_fn(move |request: Request<Body>| {
                let (status, body) = response.take().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), None);
                async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        )
    }

    #[tokio::test]
    async fn reads_exact_and_prioritized_claim_requests_and_reported_allocations() {
        let claim = descriptor("ResourceClaim", "resourceclaims", "v1", Scope::Namespaced);
        let mut object = manifest(&claim);
        object["spec"] = json!({"devices": {"requests": [
            {"name": "accelerator", "exactly": {"deviceClassName": "gpu", "allocationMode": "ExactCount", "count": 2}},
            {"name": "fallback", "firstAvailable": [
                {"name": "preferred", "deviceClassName": "gpu-fast"},
                {"name": "fallback", "deviceClassName": "gpu-basic", "allocationMode": "All"}
            ]}
        ]}});
        object["status"] = json!({
            "allocation": {
                "allocationTimestamp": "2026-01-02T03:00:00Z",
                "devices": {"results": [
                    {"request": "fallback/preferred", "driver": "gpu.example.invalid", "pool": "pool-a", "device": "device-a"}
                ], "config": [{"opaque": {"parameters": {"secretRef": {"name": "fixture-confidential"}}}}]}
            },
            "reservedFor": [{"resource": "pods", "name": "consumer", "uid": "pod-uid"}],
            "devices": [{"data": {"private": "fixture-confidential"}}]
        });
        let client = fixture(
            "/apis/resource.k8s.io/v1/namespaces/team/resourceclaims/example",
            Some((StatusCode::OK, object)),
        );
        let summary = describe(&client, &claim, &selected(&claim.scope))
            .await
            .unwrap();
        assert_eq!(summary.object, selected(&claim.scope));
        assert_eq!(summary.api_version, "resource.k8s.io/v1");
        assert!(!format!("{summary:?}").contains("fixture-confidential"));
        let DraDetails::ResourceClaim(claim) = summary.details else {
            panic!("expected ResourceClaim summary");
        };
        let requests = claim.requests.unwrap();
        assert_eq!(requests[0].exactly.as_ref().unwrap().count, Some(2));
        let alternatives = requests[1].first_available.as_ref().unwrap();
        assert_eq!(alternatives[0].target.device_class_name, "gpu-fast");
        assert_eq!(alternatives[0].target.count, None);
        assert_eq!(
            alternatives[1].target.allocation_mode.as_deref(),
            Some("All")
        );
        let status = claim.status.unwrap();
        let allocation = status.allocation.unwrap();
        assert_eq!(
            allocation.allocated_at,
            Some("2026-01-02T03:00:00Z".parse().unwrap())
        );
        let devices = allocation.devices.unwrap();
        assert_eq!(devices[0].request, "fallback/preferred");
        assert_eq!(devices[0].driver, "gpu.example.invalid");
        assert_eq!(devices[0].pool, "pool-a");
        assert_eq!(devices[0].device, "device-a");
        assert_eq!(status.reserved_for.unwrap()[0].name, "consumer");
    }

    #[tokio::test]
    async fn reads_legacy_claim_requests_and_preserves_missing_status() {
        let claim = descriptor(
            "ResourceClaim",
            "resourceclaims",
            "v1beta1",
            Scope::Namespaced,
        );
        let mut object = manifest(&claim);
        object["spec"] = json!({"devices": {"requests": [
            {"name": "accelerator", "deviceClassName": "gpu", "count": 1}
        ]}});
        for reported in [false, true] {
            if reported {
                object["status"] = json!({});
            }
            let client = fixture(
                "/apis/resource.k8s.io/v1beta1/namespaces/team/resourceclaims/example",
                Some((StatusCode::OK, object.clone())),
            );
            let summary = describe(&client, &claim, &selected(&claim.scope))
                .await
                .unwrap();
            let DraDetails::ResourceClaim(claim) = summary.details else {
                panic!("expected ResourceClaim summary");
            };
            assert_eq!(
                claim.status,
                reported.then_some(ClaimStatus {
                    allocation: None,
                    reserved_for: None
                })
            );
            let requests = claim.requests.unwrap();
            let target = requests[0].exactly.as_ref().unwrap();
            assert_eq!(target.device_class_name, "gpu");
            assert_eq!(target.count, Some(1));
            assert_eq!(target.allocation_mode, None);
        }
    }

    #[tokio::test]
    async fn reads_only_curated_device_class_fields_at_cluster_scope() {
        let class = descriptor("DeviceClass", "deviceclasses", "v1beta2", Scope::Cluster);
        let mut object = manifest(&class);
        object["spec"] = json!({
            "extendedResourceName": "example.invalid/gpu",
            "selectors": [{"cel": {"expression": "fixture-confidential"}}],
            "config": [{"opaque": {"driver": "gpu.example.invalid", "parameters": {
                "secretRef": {"name": "fixture-confidential"}
            }}}]
        });
        let client = fixture(
            "/apis/resource.k8s.io/v1beta2/deviceclasses/example",
            Some((StatusCode::OK, object)),
        );
        let summary = describe(&client, &class, &selected(&class.scope))
            .await
            .unwrap();
        assert_eq!(summary.object.namespace, None);
        assert_eq!(
            summary.details,
            DraDetails::DeviceClass(Some(DeviceClassSummary {
                extended_resource_name: Some("example.invalid/gpu".into()),
                selector_count: Some(1),
                opaque_drivers: Some(vec!["gpu.example.invalid".into()]),
            }))
        );
        assert!(!format!("{summary:?}").contains("fixture-confidential"));
    }

    #[tokio::test]
    async fn projects_only_the_nested_template_requests_in_priority_order() {
        let template = descriptor(
            "ResourceClaimTemplate",
            "resourceclaimtemplates",
            "v1beta2",
            Scope::Namespaced,
        );
        let path = "/apis/resource.k8s.io/v1beta2/namespaces/team/resourceclaimtemplates/example";
        let mut object = manifest(&template);
        object["spec"] = json!({
            "metadata": {"annotations": {"fixture": "private-annotation"}},
            "spec": {"devices": {
                "requests": [
                    {"name": "fallback", "firstAvailable": [
                        {"name": "fast", "deviceClassName": "gpu-fast"},
                        {"name": "slow", "deviceClassName": "gpu-slow"}
                    ]}
                ],
                "config": [{"opaque": {"parameters": {"fixture": "private-parameter"}}}]
            }}
        });
        let client = fixture(path, Some((StatusCode::OK, object.clone())));
        let summary = describe(&client, &template, &selected(&template.scope))
            .await
            .unwrap();
        assert_eq!(summary.api_version, "resource.k8s.io/v1beta2");
        assert!(!format!("{summary:?}").contains("private-"));
        let DraDetails::ResourceClaimTemplate(Some(requests)) = summary.details else {
            panic!("expected template requests");
        };
        assert_eq!(requests[0].name, "fallback");
        let alternatives = requests[0].first_available.as_ref().unwrap();
        assert_eq!(alternatives[0].target.device_class_name, "gpu-fast");
        assert_eq!(alternatives[1].target.device_class_name, "gpu-slow");

        for (devices, expected) in [
            (json!({}), None),
            (json!({"requests": []}), Some(Vec::new())),
        ] {
            object["spec"]["spec"]["devices"] = devices;
            let client = fixture(path, Some((StatusCode::OK, object.clone())));
            let summary = describe(&client, &template, &selected(&template.scope))
                .await
                .unwrap();
            assert_eq!(summary.details, DraDetails::ResourceClaimTemplate(expected));
        }
    }

    #[tokio::test]
    async fn projects_cluster_slice_pool_and_counts_without_device_or_selector_details() {
        let slice = descriptor("ResourceSlice", "resourceslices", "v1", Scope::Cluster);
        let path = "/apis/resource.k8s.io/v1/resourceslices/example";
        let selected = selected(&slice.scope);
        let mut object = manifest(&slice);
        object["spec"] = json!({
            "driver": "gpu.example.invalid",
            "pool": {"name": "pool-a", "generation": 7, "resourceSliceCount": 2},
            "nodeSelector": {"nodeSelectorTerms": [{"matchExpressions": [
                {"key": "private-selector", "operator": "Exists"}
            ]}]},
            "devices": [{"name": "private-device", "attributes": {"fixture": {"string": "private-attribute"}}}]
        });
        let client = fixture(path, Some((StatusCode::OK, object.clone())));
        let summary = describe(&client, &slice, &selected).await.unwrap();
        assert_eq!(summary.object, selected);
        assert!(!format!("{summary:?}").contains("private-"));
        assert_eq!(
            summary.details,
            DraDetails::ResourceSlice(Some(ResourceSliceSummary {
                driver: Some("gpu.example.invalid".into()),
                pool: Some(ResourcePoolSummary {
                    name: Some("pool-a".into()),
                    generation: Some(7),
                    resource_slice_count: Some(2),
                }),
                node_selector: Some(SliceNodeSelector {
                    term_count: Some(1)
                }),
                device_count: Some(1),
            }))
        );

        for (spec, selector, count) in [
            (json!({}), None, None),
            (
                json!({"nodeSelector": {"nodeSelectorTerms": []}, "devices": []}),
                Some(SliceNodeSelector {
                    term_count: Some(0),
                }),
                Some(0),
            ),
        ] {
            object["spec"] = spec;
            let client = fixture(path, Some((StatusCode::OK, object.clone())));
            let summary = describe(&client, &slice, &selected).await.unwrap();
            let DraDetails::ResourceSlice(Some(details)) = summary.details else {
                panic!("expected slice summary");
            };
            assert_eq!(details.node_selector, selector);
            assert_eq!(details.device_count, count);
            assert_eq!(details.pool, None);
        }

        object["metadata"]["uid"] = json!("replaced");
        let client = fixture(path, Some((StatusCode::OK, object)));
        assert!(matches!(
            describe(&client, &slice, &selected).await,
            Err(GenericResourceError::InvalidResponse)
        ));
    }

    #[tokio::test]
    async fn rejects_wrong_scope_uid_version_and_malformed_fields() {
        const PATH: &str = "/apis/resource.k8s.io/v1/namespaces/team/resourceclaims/example";
        let mut claim = descriptor("ResourceClaim", "resourceclaims", "v1", Scope::Namespaced);
        let selected = selected(&claim.scope);
        assert!(matches!(
            describe(
                &fixture(PATH, None),
                &claim,
                &GenericObjectSummary {
                    uid: None,
                    ..selected.clone()
                }
            )
            .await,
            Err(GenericResourceError::InvalidSelection)
        ));
        claim.scope = Scope::Cluster;
        assert!(matches!(
            describe(&fixture(PATH, None), &claim, &selected).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        claim.scope = Scope::Namespaced;
        for (section, key, replacement) in [
            ("metadata", "uid", json!("replaced")),
            ("metadata", "namespace", json!("other")),
            (
                "spec",
                "devices",
                json!({"requests": [{"name": "invalid", "count": "two"}]}),
            ),
        ] {
            let mut object = manifest(&claim);
            object[section][key] = replacement;
            let client = fixture(PATH, Some((StatusCode::OK, object)));
            assert!(matches!(
                describe(&client, &claim, &selected).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }
        let mut object = manifest(&claim);
        object["apiVersion"] = json!("resource.k8s.io/v1beta1");
        assert!(matches!(
            describe(
                &fixture(PATH, Some((StatusCode::OK, object))),
                &claim,
                &selected
            )
            .await,
            Err(GenericResourceError::InvalidResponse)
        ));
        let not_found = fixture(PATH, Some((StatusCode::NOT_FOUND, json!({}))));
        assert!(matches!(
            describe(&not_found, &claim, &selected).await,
            Err(GenericResourceError::NotFound)
        ));
    }
}
