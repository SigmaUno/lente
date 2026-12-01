use k8s_openapi::jiff::Timestamp;
use kube::Client;
use tokio::sync::mpsc;

use crate::{
    admission_policy::{self, AdmissionPolicySummary},
    application_groups::{self, ApplicationGrouping},
    argo_application::{self, ArgoApplicationDetails, ArgoSummary},
    cluster_overview::{self, ClusterOverview},
    configmap_edit::{ConfigMapEditError, ConfigMapEditor},
    cronjob_details::{self, CronJobDetails, CronJobDetailsError},
    deployment_delete::{DeploymentDeleteError, DeploymentDeleter},
    deployment_details::{self, DeploymentDetails, DeploymentDetailsError, DeploymentSelection},
    deployment_logs::{self, DeploymentLogSources, DeploymentLogsError},
    deployment_restart::{DeploymentRestartError, DeploymentRestarter},
    deployment_scale::{DeploymentScaleError, DeploymentScaler},
    discovery::{self, DiscoveredResource, DiscoveryCatalog, DiscoveryError},
    dra::{self, DraSummary},
    event_watch::{self, EventWatchError, EventWatchState},
    flux::{self, FluxSummary},
    gateway_api::{self, GatewayApiError, GatewayApiSummary},
    generic_resources::{
        self, GenericObjectSummary, GenericResourceError, ObjectWatchError, ObjectWatchState,
    },
    helm_inventory::{self, HelmReleaseRevision},
    kubeconfig::{ApprovedExecContext, ExecTrustError},
    node_cordon::NodeCordoner,
    node_drain::{self, DrainPreview, NodeDrainError, NodeDrainer},
    node_inventory::{self, NodeInventoryError, NodeSummary},
    node_requests::{self, NodeResourceRequests, NodeResourceRequestsError},
    opencost::{self, AllocationWindow, NamespaceAllocation, OpenCostError, OpenCostService},
    pod_delete::{PodDeleteError, PodDeleter},
    pod_details::{self, PodDetails, PodDetailsError},
    pod_eviction::{PodEvictionError, PodEvictor},
    pod_logs::{self, PodLogError, PodLogOptions},
    pod_session::{self, PodSessionError, PodSessionEvent, PodSessionHandle, PodSessionRequest},
    pod_trivy::{self, PodReportLinks, PodReportLinksError},
    pod_watch::{self, PodWatchError, PodWatchState},
    pods::{self, PodListError, PodSummary},
    port_forward::{
        self, PortForwardError, PortForwardHandle, PortForwardRequest, PortForwardState,
    },
    prometheus_history::{
        self, HistoryRange, PodHistory, PodHistoryError, PodHistoryTarget, ServiceProxySource,
    },
    pvc_usage::{self, BoundPvc, PodPvcSelection, PvcUsage, PvcUsageError},
    resource_metrics::{self, MetricsError, ResourceMetric},
    resource_watch::{self, ResourceWatchState},
    resources::{
        self, DeploymentSummary, EventSummary, NamespaceSummary, ResourceListError, ServiceSummary,
    },
    secret_metadata::{self, SecretMetadata, SecretMetadataError},
    service_details::{self, ServiceDetails, ServiceDetailsError},
    trivy_report::{self, TrivyReportError, TrivyReportSummary, VulnerabilityReportSummary},
    workload_summary::{self, WorkloadSummary},
};

impl ApprovedExecContext {
    /// Create a context- and namespace-scoped read session on Tokio.
    pub async fn open_session(&self) -> Result<KubeSession, ExecTrustError> {
        let identity = self.identity();
        resources::validate_namespace(&identity.namespace)
            .map_err(|_| ExecTrustError::InvalidNamespace)?;
        let client = self.build_session_client().await?;
        Ok(KubeSession {
            context: identity.context.clone(),
            client,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionScope<'a> {
    pub context: &'a str,
    pub namespace: &'a str,
}

/// A read session opened from an explicitly approved exec configuration.
/// Clones share the client and its kube-rs credential refresh state.
#[derive(Clone)]
pub struct KubeSession {
    context: String,
    client: Client,
}

impl KubeSession {
    pub async fn load_overview(&self) -> Result<ClusterOverview, ResourceListError> {
        cluster_overview::load(&self.client).await
    }

    pub fn scope(&self) -> SessionScope<'_> {
        SessionScope {
            context: &self.context,
            namespace: self.client.default_namespace(),
        }
    }

    /// Expiry for client-certificate credentials. Reopen the session with the approval when needed.
    pub fn valid_until(&self) -> Option<Timestamp> {
        *self.client.valid_until()
    }

    pub async fn list_pods(&self) -> Result<Vec<PodSummary>, PodListError> {
        pods::list_with_client(&self.client).await
    }

    pub async fn watch_pods(
        &self,
        updates: tokio::sync::watch::Sender<PodWatchState>,
    ) -> Result<(), PodWatchError> {
        pod_watch::watch_pods(&self.client, updates).await
    }

    pub async fn watch_pods_all_namespaces(
        &self,
        updates: tokio::sync::watch::Sender<PodWatchState>,
    ) -> Result<(), PodWatchError> {
        pod_watch::watch_pods_all_namespaces(&self.client, updates).await
    }

    pub async fn watch_deployments(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<DeploymentSummary>>,
    ) {
        resource_watch::watch_deployments_with_client(&self.client, updates).await
    }

    pub async fn watch_deployments_all_namespaces(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<DeploymentSummary>>,
    ) {
        resource_watch::watch_deployments_all_namespaces_with_client(&self.client, updates).await
    }

    pub async fn watch_services(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<ServiceSummary>>,
    ) {
        resource_watch::watch_services_with_client(&self.client, updates).await
    }

    pub async fn watch_services_all_namespaces(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<ServiceSummary>>,
    ) {
        resource_watch::watch_services_all_namespaces_with_client(&self.client, updates).await
    }

    pub async fn watch_namespaces(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<NamespaceSummary>>,
    ) {
        resource_watch::watch_namespaces_with_client(&self.client, updates).await
    }

    pub async fn watch_nodes(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<NodeSummary>>,
    ) {
        resource_watch::watch_nodes_with_client(&self.client, updates).await
    }

    pub async fn watch_secret_metadata(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<SecretMetadata>>,
    ) {
        resource_watch::watch_secret_metadata_with_client(&self.client, updates).await
    }

    pub async fn watch_helm_revisions(
        &self,
        updates: tokio::sync::watch::Sender<ResourceWatchState<HelmReleaseRevision>>,
    ) {
        resource_watch::watch_helm_revisions_with_client(&self.client, updates).await
    }

    pub async fn list_deployments(&self) -> Result<Vec<DeploymentSummary>, ResourceListError> {
        resources::deployments(&self.client).await
    }

    pub async fn list_services(&self) -> Result<Vec<ServiceSummary>, ResourceListError> {
        resources::services(&self.client).await
    }

    pub async fn list_services_in_namespace(
        &self,
        namespace: &str,
    ) -> Result<Vec<ServiceSummary>, ResourceListError> {
        resources::services_in_namespace(&self.client, namespace).await
    }

    pub async fn list_application_groups(&self) -> Result<ApplicationGrouping, ResourceListError> {
        application_groups::group(&self.client).await
    }

    pub async fn list_namespaces(&self) -> Result<Vec<NamespaceSummary>, ResourceListError> {
        resources::namespaces(&self.client).await
    }

    pub async fn node_resource_requests(
        &self,
        name: &str,
        uid: &str,
    ) -> Result<NodeResourceRequests, NodeResourceRequestsError> {
        node_requests::read(&self.client, name, uid).await
    }

    pub async fn list_nodes(&self) -> Result<Vec<NodeSummary>, NodeInventoryError> {
        node_inventory::list(&self.client).await
    }

    pub fn node_cordoner(&self) -> NodeCordoner {
        NodeCordoner::from_client(self.client.clone())
    }

    pub async fn preview_node_drain(
        &self,
        name: &str,
        uid: &str,
    ) -> Result<DrainPreview, NodeDrainError> {
        node_drain::preview(&self.client, name, uid).await
    }

    pub fn node_drainer(&self) -> NodeDrainer {
        NodeDrainer::from_client(self.client.clone())
    }

    pub fn pod_deleter(&self) -> Result<PodDeleter, PodDeleteError> {
        PodDeleter::from_client(self.client.clone())
    }

    pub fn pod_evictor(&self) -> Result<PodEvictor, PodEvictionError> {
        PodEvictor::from_client(self.client.clone())
    }

    pub async fn list_events(&self) -> Result<Vec<EventSummary>, ResourceListError> {
        resources::events(&self.client).await
    }

    pub async fn list_events_all_namespaces(&self) -> Result<Vec<EventSummary>, ResourceListError> {
        resources::events_all_namespaces(&self.client).await
    }

    pub async fn watch_events(
        &self,
        all_namespaces: bool,
        updates: tokio::sync::watch::Sender<EventWatchState>,
    ) -> Result<(), EventWatchError> {
        event_watch::watch_with_client(&self.client, all_namespaces, updates).await
    }

    pub async fn list_secret_metadata(&self) -> Result<Vec<SecretMetadata>, SecretMetadataError> {
        secret_metadata::list(&self.client).await
    }

    pub async fn list_helm_revisions(
        &self,
    ) -> Result<Vec<HelmReleaseRevision>, SecretMetadataError> {
        helm_inventory::list(&self.client).await
    }

    pub async fn list_pod_metrics(&self) -> Result<Vec<ResourceMetric>, MetricsError> {
        resource_metrics::pod_metrics(&self.client).await
    }

    pub async fn list_node_metrics(&self) -> Result<Vec<ResourceMetric>, MetricsError> {
        resource_metrics::node_metrics(&self.client).await
    }

    pub async fn namespace_allocations(
        &self,
        source: &OpenCostService,
        window: AllocationWindow,
    ) -> Result<Vec<NamespaceAllocation>, OpenCostError> {
        opencost::allocations(&self.client, source, window).await
    }

    pub async fn pod_history(
        &self,
        source: &ServiceProxySource,
        pod: &PodHistoryTarget,
        range: HistoryRange,
    ) -> Result<PodHistory, PodHistoryError> {
        prometheus_history::history(&self.client, source, pod, range).await
    }

    pub async fn pod_pvc_usage(
        &self,
        selected: &PodPvcSelection,
    ) -> Result<PvcUsage, PvcUsageError> {
        pvc_usage::usage(&self.client, selected).await
    }

    pub async fn verify_bound_pvc(&self, name: &str) -> Result<BoundPvc, PvcUsageError> {
        pvc_usage::verify_claim(&self.client, name).await
    }

    pub async fn discover(&self) -> Result<DiscoveryCatalog, DiscoveryError> {
        discovery::discover_with_client(&self.client).await
    }

    pub async fn list_objects(
        &self,
        resource: &DiscoveredResource,
    ) -> Result<Vec<GenericObjectSummary>, GenericResourceError> {
        generic_resources::list(&self.client, resource).await
    }

    pub async fn list_objects_with_display(
        &self,
        resource: &DiscoveredResource,
    ) -> Result<
        (
            Vec<GenericObjectSummary>,
            std::collections::HashMap<String, generic_resources::ObjectDisplayMeta>,
        ),
        GenericResourceError,
    > {
        generic_resources::list_with_display(&self.client, resource).await
    }

    pub async fn list_objects_all_namespaces_with_display(
        &self,
        resource: &DiscoveredResource,
    ) -> Result<
        (
            Vec<GenericObjectSummary>,
            std::collections::HashMap<String, generic_resources::ObjectDisplayMeta>,
        ),
        GenericResourceError,
    > {
        generic_resources::list_all_namespaces_with_display(&self.client, resource).await
    }

    pub async fn watch_objects(
        &self,
        resource: &DiscoveredResource,
        updates: tokio::sync::watch::Sender<ObjectWatchState>,
    ) -> Result<(), std::sync::Arc<ObjectWatchError>> {
        generic_resources::watch_with_client(&self.client, resource, updates).await
    }

    pub async fn watch_objects_all_namespaces(
        &self,
        resource: &DiscoveredResource,
        updates: tokio::sync::watch::Sender<ObjectWatchState>,
    ) -> Result<(), std::sync::Arc<ObjectWatchError>> {
        generic_resources::watch_all_namespaces_with_client(&self.client, resource, updates).await
    }

    pub async fn get_object_yaml(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<String, GenericResourceError> {
        generic_resources::get(&self.client, resource, selected).await
    }

    pub async fn describe_pod(&self, name: &str) -> Result<PodDetails, PodDetailsError> {
        pod_details::describe_with_client(&self.client, name).await
    }

    pub async fn open_pod_session(
        &self,
        request: PodSessionRequest,
    ) -> Result<(PodSessionHandle, mpsc::Receiver<PodSessionEvent>), PodSessionError> {
        pod_session::open_with_client(&self.client, request).await
    }

    pub async fn start_port_forward(
        &self,
        request: PortForwardRequest,
    ) -> Result<
        (
            PortForwardHandle,
            tokio::sync::watch::Receiver<PortForwardState>,
        ),
        PortForwardError,
    > {
        port_forward::start_with_client(&self.client, request).await
    }

    pub async fn describe_gateway_api(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<GatewayApiSummary, GatewayApiError> {
        gateway_api::describe(&self.client, resource, selected).await
    }

    pub async fn describe_workload(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<WorkloadSummary, GenericResourceError> {
        workload_summary::describe(&self.client, resource, selected).await
    }

    pub async fn describe_dra(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<DraSummary, GenericResourceError> {
        dra::describe(&self.client, resource, selected).await
    }

    pub async fn describe_admission_policy(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<AdmissionPolicySummary, GenericResourceError> {
        admission_policy::describe(&self.client, resource, selected).await
    }

    pub async fn describe_deployment(
        &self,
        name: &str,
    ) -> Result<DeploymentDetails, DeploymentDetailsError> {
        deployment_details::describe(&self.client, name).await
    }

    pub async fn describe_service(
        &self,
        selected: &ServiceSummary,
    ) -> Result<ServiceDetails, ServiceDetailsError> {
        service_details::describe(&self.client, selected).await
    }

    pub async fn describe_selected_deployment(
        &self,
        selection: &DeploymentSelection,
    ) -> Result<DeploymentDetails, DeploymentDetailsError> {
        deployment_details::describe_selected(&self.client, selection).await
    }

    pub async fn list_deployment_log_sources(
        &self,
        selection: &DeploymentSelection,
    ) -> Result<DeploymentLogSources, DeploymentLogsError> {
        deployment_logs::list_sources(&self.client, selection).await
    }

    pub async fn describe_argo_application(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<ArgoApplicationDetails, GenericResourceError> {
        argo_application::describe(&self.client, resource, selected).await
    }

    pub async fn describe_argo_summary(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<ArgoSummary, GenericResourceError> {
        argo_application::describe_summary(&self.client, resource, selected).await
    }

    pub async fn describe_flux(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<FluxSummary, GenericResourceError> {
        flux::describe(&self.client, resource, selected).await
    }

    pub async fn list_pod_report_links(
        &self,
        pod: &GenericObjectSummary,
    ) -> Result<PodReportLinks, PodReportLinksError> {
        pod_trivy::list(&self.client, pod).await
    }

    pub async fn describe_trivy_report(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<TrivyReportSummary, TrivyReportError> {
        trivy_report::describe_report(&self.client, resource, selected).await
    }

    pub async fn describe_vulnerability_report(
        &self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<VulnerabilityReportSummary, TrivyReportError> {
        trivy_report::describe(&self.client, resource, selected).await
    }

    pub async fn describe_cronjob(
        &self,
        selected: &GenericObjectSummary,
    ) -> Result<CronJobDetails, CronJobDetailsError> {
        cronjob_details::describe(&self.client, selected).await
    }

    pub fn deployment_scaler(&self) -> Result<DeploymentScaler, DeploymentScaleError> {
        DeploymentScaler::from_client(self.client.clone())
    }

    pub fn deployment_restarter(&self) -> Result<DeploymentRestarter, DeploymentRestartError> {
        DeploymentRestarter::from_client(self.client.clone())
    }

    pub fn deployment_deleter(&self) -> Result<DeploymentDeleter, DeploymentDeleteError> {
        DeploymentDeleter::from_client(self.client.clone())
    }

    pub fn configmap_editor(&self) -> Result<ConfigMapEditor, ConfigMapEditError> {
        ConfigMapEditor::from_client(self.client.clone())
    }

    pub async fn stream_pod_logs(
        &self,
        pod: &str,
        options: PodLogOptions,
        lines: mpsc::Sender<String>,
    ) -> Result<(), PodLogError> {
        pod_logs::stream_with_client(&self.client, pod, options, lines).await
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future};

    use http::{Method, Request, Response};
    use kube::client::Body;
    use tower::service_fn;

    use super::*;

    fn log_options() -> PodLogOptions {
        PodLogOptions {
            container: "app".into(),
            previous: false,
            follow: false,
            expected_uid: None,
        }
    }

    #[tokio::test]
    async fn reuses_one_scoped_client_for_snapshots_details_and_logs() {
        let mut responses = VecDeque::from([
            (
                "/api/v1/namespaces/team/pods",
                r#"{"apiVersion":"v1","kind":"PodList","items":[]}"#,
            ),
            (
                "/apis/apps/v1/namespaces/team/deployments",
                r#"{"apiVersion":"apps/v1","kind":"DeploymentList","items":[]}"#,
            ),
            (
                "/api/v1/namespaces/team/services",
                r#"{"apiVersion":"v1","kind":"ServiceList","items":[]}"#,
            ),
            (
                "/api/v1/namespaces/monitoring/services",
                r#"{"apiVersion":"v1","kind":"ServiceList","items":[{"metadata":{"namespace":"monitoring","name":"prometheus","uid":"fixture-source"}}]}"#,
            ),
            (
                "/api/v1/namespaces/team/secrets",
                r#"{"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","items":[]}"#,
            ),
            (
                "/api/v1/namespaces",
                r#"{"apiVersion":"v1","kind":"NamespaceList","items":[]}"#,
            ),
            (
                "/api/v1/nodes",
                r#"{"apiVersion":"v1","kind":"NodeList","items":[]}"#,
            ),
            (
                "/api/v1/namespaces/team/events",
                r#"{"apiVersion":"v1","kind":"EventList","items":[]}"#,
            ),
            (
                "/api/v1/events",
                r#"{"apiVersion":"v1","kind":"EventList","metadata":{"resourceVersion":"1"},"items":[]}"#,
            ),
            (
                "/api/v1/namespaces/team/pods/web",
                r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"web","namespace":"team","uid":"pod-uid"}}"#,
            ),
            (
                "/api/v1/namespaces/team/events",
                r#"{"apiVersion":"v1","kind":"EventList","items":[]}"#,
            ),
            (
                "/apis/apps/v1/namespaces/team/deployments/web",
                r#"{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web","namespace":"team","uid":"deployment-uid"}}"#,
            ),
            (
                "/apis/apps/v1/namespaces/team/replicasets",
                r#"{"apiVersion":"apps/v1","kind":"ReplicaSetList","items":[]}"#,
            ),
            ("/api/v1/namespaces/team/pods/web/log", "fixture line\n"),
        ]);
        let client = Client::new(
            service_fn(move |request: Request<Body>| {
                let (path, response) = responses.pop_front().expect("unexpected request");
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                future::ready(Ok::<_, Infallible>(Response::new(Body::from(
                    response.as_bytes().to_vec(),
                ))))
            }),
            "team",
        );
        let session = KubeSession {
            context: "fixture".into(),
            client,
        };
        let clone = session.clone();
        assert_eq!(clone.scope().context, "fixture");
        assert_eq!(clone.scope().namespace, "team");
        assert!(session.list_pods().await.unwrap().is_empty());
        assert!(clone.list_deployments().await.unwrap().is_empty());
        assert!(session.list_services().await.unwrap().is_empty());
        let sources = clone
            .list_services_in_namespace("monitoring")
            .await
            .unwrap();
        assert_eq!(sources[0].uid.as_deref(), Some("fixture-source"));
        assert_eq!(clone.scope().namespace, "team");
        assert!(clone.list_secret_metadata().await.unwrap().is_empty());
        assert!(session.list_namespaces().await.unwrap().is_empty());
        assert!(clone.list_nodes().await.unwrap().is_empty());
        assert!(session.list_events().await.unwrap().is_empty());
        assert!(clone.list_events_all_namespaces().await.unwrap().is_empty());
        assert_eq!(session.scope().namespace, "team");
        assert_eq!(clone.describe_pod("web").await.unwrap().uid, "pod-uid");
        assert_eq!(
            session.describe_deployment("web").await.unwrap().uid,
            "deployment-uid"
        );
        let (lines, mut receiver) = mpsc::channel(1);
        clone
            .stream_pod_logs("web", log_options(), lines)
            .await
            .unwrap();
        assert_eq!(receiver.recv().await.as_deref(), Some("fixture line"));
        assert_eq!(receiver.recv().await, None);
    }

    #[tokio::test]
    async fn preserves_redacted_refresh_failures_on_every_read_path() {
        use ExecTrustError::HelperUnavailable;

        let session = KubeSession {
            context: "fixture".into(),
            client: Client::new(
                service_fn(|_: Request<Body>| {
                    future::ready(Err::<Response<Body>, _>(HelperUnavailable))
                }),
                "team",
            ),
        };
        assert!(matches!(
            session.list_pods().await,
            Err(PodListError::CredentialRefresh(HelperUnavailable))
        ));
        assert!(matches!(
            session.list_deployments().await,
            Err(ResourceListError::CredentialRefresh(HelperUnavailable))
        ));
        assert!(matches!(
            session.describe_pod("web").await,
            Err(PodDetailsError::CredentialRefresh(HelperUnavailable))
        ));
        assert!(matches!(
            session.describe_deployment("web").await,
            Err(DeploymentDetailsError::Request(
                ResourceListError::CredentialRefresh(HelperUnavailable)
            ))
        ));
        let (lines, _receiver) = mpsc::channel(1);
        assert!(matches!(
            session.stream_pod_logs("web", log_options(), lines).await,
            Err(PodLogError::CredentialRefresh(HelperUnavailable))
        ));
    }
}
