use http::StatusCode;
use k8s_openapi::{api::core::v1::Service, serde::Deserialize};
use kube::{
    Client,
    api::{GetParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;

use crate::resources::{
    ResourceListError, request_json_with_status, valid_resource_uid, validate_namespace,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProxySource {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub port: u16,
}

#[derive(Debug, Error)]
pub enum ServiceProxyError {
    #[error("Select a Service with a valid namespace, name, UID, and unambiguous TCP port.")]
    InvalidSource,
    #[error("The selected Service was not found. Refresh the Service selection.")]
    NotFound,
    #[error("The selected Service changed or was replaced. Refresh the Service selection.")]
    Changed,
    #[error("The selected credentials need permission to get the Service.")]
    Forbidden,
    #[error("The selected Service is unavailable as a proxy source.")]
    Unavailable,
    #[error("Kubernetes returned a malformed Service response.")]
    Malformed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

pub(crate) struct ServiceProxy<'a> {
    source: &'a ServiceProxySource,
    collection: String,
}

impl<'a> ServiceProxy<'a> {
    pub(crate) fn new(source: &'a ServiceProxySource) -> Result<Self, ServiceProxyError> {
        if validate_namespace(&source.namespace).is_err()
            || validate_namespace(&source.name).is_err()
            || !valid_resource_uid(&source.uid)
            || source.port == 0
        {
            return Err(ServiceProxyError::InvalidSource);
        }
        Ok(Self {
            source,
            collection: Service::url_path(&(), Some(&source.namespace)),
        })
    }

    pub(crate) fn path(&self) -> String {
        format!(
            "{}/{}:{}/proxy",
            self.collection, self.source.name, self.source.port
        )
    }

    pub(crate) async fn verify(&self, client: &Client) -> Result<(), ServiceProxyError> {
        let source = self.source;
        let request = Request::new(self.collection.clone())
            .get(&source.name, &GetParams::default())
            .map_err(|_| ServiceProxyError::InvalidSource)?;
        let (status, manifest): (_, Value) =
            request_json_with_status(client, request, "proxy Service")
                .await
                .map_err(|error| match error {
                    ResourceListError::Api { status: 404, .. } => ServiceProxyError::NotFound,
                    ResourceListError::Api { status: 403, .. } => ServiceProxyError::Forbidden,
                    ResourceListError::InvalidResponse(_) => ServiceProxyError::Malformed,
                    error => error.into(),
                })?;
        if status != StatusCode::OK
            || manifest["apiVersion"] != "v1"
            || manifest["kind"] != "Service"
        {
            return Err(ServiceProxyError::Malformed);
        }
        let service = Service::deserialize(&manifest).map_err(|_| ServiceProxyError::Malformed)?;
        if service.metadata.namespace.as_deref() != Some(&source.namespace)
            || service.metadata.name.as_deref() != Some(&source.name)
            || service.metadata.uid.as_deref() != Some(&source.uid)
        {
            return Err(ServiceProxyError::Changed);
        }
        let spec = service.spec.ok_or(ServiceProxyError::Unavailable)?;
        if service.metadata.deletion_timestamp.is_some()
            || spec.type_.as_deref() == Some("ExternalName")
            || spec
                .external_name
                .as_deref()
                .is_some_and(|name| !name.is_empty())
        {
            return Err(ServiceProxyError::Unavailable);
        }
        let mut ports = spec
            .ports
            .into_iter()
            .flatten()
            .filter(|port| port.port == i32::from(source.port));
        let port = ports.next().ok_or(ServiceProxyError::InvalidSource)?;
        if port.protocol.as_deref().unwrap_or("TCP") != "TCP" || ports.next().is_some() {
            return Err(ServiceProxyError::InvalidSource);
        }
        Ok(())
    }
}
