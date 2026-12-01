use std::sync::Arc;

use lente_kube::{
    admission_policy::{AdmissionPolicySummary, describe_admission_policy},
    argo_application::{ArgoSummary, describe_argo_summary},
    configmap_edit::ConfigMapEditor,
    cronjob_details::{CronJobDetails, describe_cronjob},
    deployment_delete::DeploymentDeleter,
    deployment_details::{
        DeploymentDetails, DeploymentSelection, describe_deployment, describe_selected_deployment,
    },
    deployment_logs::{DeploymentLogSources, list_deployment_log_sources},
    deployment_restart::DeploymentRestarter,
    deployment_scale::DeploymentScaler,
    discovery::{DiscoveredResource, DiscoveryCatalog, discover},
    dra::{DraSummary, describe_dra},
    flux::{FluxSummary, describe_flux},
    gateway_api::{GatewayApiSummary, describe_gateway_api},
    generic_resources::{
        GenericObjectSummary, GenericResourceError, ObjectDisplayMeta, ObjectWatchError,
        ObjectWatchState, get_object_yaml, list_objects_all_namespaces_with_display,
        list_objects_with_display, watch_objects, watch_objects_all_namespaces,
    },
    kubeconfig::TrustedKubeconfig,
    node_cordon::NodeCordoner,
    node_drain::{DrainPreview, NodeDrainer, preview_node_drain},
    node_requests::{NodeResourceRequests, node_resource_requests},
    opencost::{AllocationWindow, NamespaceAllocation, OpenCostService, namespace_allocations},
    pod_delete::PodDeleter,
    pod_details::{PodDetails, describe_pod},
    pod_eviction::PodEvictor,
    pod_logs::{PodLogOptions, stream_pod_logs},
    pod_session::{
        PodSessionError, PodSessionEvent, PodSessionHandle, PodSessionRequest, open_pod_session,
    },
    pod_trivy::{PodReportLinks, list_pod_report_links},
    port_forward::{
        PortForwardError, PortForwardHandle, PortForwardRequest, PortForwardState,
        start_port_forward,
    },
    prometheus_history::{
        HistoryRange, PodHistory, PodHistoryTarget, ServiceProxySource, pod_history,
    },
    pvc_usage::{BoundPvc, PodPvcSelection, PvcUsage, pod_pvc_usage, verify_bound_pvc},
    resource_metrics::{ResourceMetric, list_node_metrics, list_pod_metrics},
    resources::{ResourceListError, ServiceSummary, list_namespaces, list_services},
    service_details::{ServiceDetails, describe_service},
    session::KubeSession,
    trivy_report::{TrivyReportSummary, describe_trivy_report},
    workload_summary::{WorkloadSummary, describe_workload},
};
use tokio::sync::{mpsc, watch};

use super::metrics::{MetricsKind, MetricsReadError};

pub(super) struct ListFailure {
    pub(super) message: String,
    pub(super) retryable: bool,
}

impl From<GenericResourceError> for ListFailure {
    fn from(error: GenericResourceError) -> Self {
        let retryable = matches!(
            error,
            GenericResourceError::ListExpired
                | GenericResourceError::Request(
                    ResourceListError::Timeout(_)
                        | ResourceListError::Connection
                        | ResourceListError::RateLimited
                        | ResourceListError::Api {
                            status: 408 | 429 | 500..=599,
                            ..
                        }
                )
        );
        Self {
            message: error.to_string(),
            retryable,
        }
    }
}

#[derive(Clone)]
pub(super) enum ReadAccess {
    Static {
        kubeconfig: Arc<TrustedKubeconfig>,
        context: String,
        namespace: String,
    },
    Approved(KubeSession),
}

impl ReadAccess {
    pub(super) async fn open_pod_session(
        self,
        request: PodSessionRequest,
    ) -> Result<(PodSessionHandle, mpsc::Receiver<PodSessionEvent>), PodSessionError> {
        match self {
            Self::Approved(session) => session.open_pod_session(request).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|_| PodSessionError::Credentials)?;
                open_pod_session(config, request).await
            }
        }
    }

    pub(super) async fn start_port_forward(
        self,
        request: PortForwardRequest,
    ) -> Result<(PortForwardHandle, watch::Receiver<PortForwardState>), PortForwardError> {
        match self {
            Self::Approved(session) => session.start_port_forward(request).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|_| PortForwardError::Credentials)?;
                start_port_forward(config, request).await
            }
        }
    }

    pub(super) async fn verify_bound_pvc(self, name: &str) -> Result<BoundPvc, String> {
        match self {
            Self::Approved(session) => session.verify_bound_pvc(name).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                verify_bound_pvc(config, name).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn pod_pvc_usage(
        self,
        selected: &PodPvcSelection,
    ) -> Result<PvcUsage, String> {
        match self {
            Self::Approved(session) => session.pod_pvc_usage(selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                pod_pvc_usage(config, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn list_namespace_names(self) -> Result<Vec<String>, String> {
        let items = match self {
            Self::Approved(session) => session.list_namespaces().await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                list_namespaces(config).await
            }
        }
        .map_err(|error| error.to_string())?;
        let mut names: Vec<String> = items.into_iter().map(|item| item.name).collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    pub(super) async fn list_services_in_namespace(
        self,
        namespace: &str,
    ) -> Result<Vec<ServiceSummary>, String> {
        match self {
            Self::Approved(session) => session.list_services_in_namespace(namespace).await,
            Self::Static {
                kubeconfig,
                context,
                ..
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(namespace))
                    .map_err(|error| error.to_string())?;
                list_services(config).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn pod_history(
        self,
        source: &ServiceProxySource,
        pod: &PodHistoryTarget,
        range: HistoryRange,
    ) -> Result<PodHistory, String> {
        match self {
            Self::Approved(session) => session.pod_history(source, pod, range).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                pod_history(config, source, pod, range).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn context_name(&self) -> &str {
        match self {
            Self::Static { context, .. } => context,
            Self::Approved(session) => session.scope().context,
        }
    }

    pub(super) fn namespace_name(&self) -> &str {
        match self {
            Self::Static { namespace, .. } => namespace,
            Self::Approved(session) => session.scope().namespace,
        }
    }

    pub(super) fn node_cordoner(self) -> Result<NodeCordoner, String> {
        match self {
            Self::Approved(session) => Ok(session.node_cordoner()),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                NodeCordoner::new(config).map_err(|error| error.to_string())
            }
        }
    }

    pub(super) async fn node_resource_requests(
        self,
        name: &str,
        uid: &str,
    ) -> Result<NodeResourceRequests, String> {
        match self {
            Self::Approved(session) => session.node_resource_requests(name, uid).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                node_resource_requests(config, name, uid).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn preview_node_drain(
        self,
        name: &str,
        uid: &str,
    ) -> Result<DrainPreview, String> {
        match self {
            Self::Approved(session) => session.preview_node_drain(name, uid).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                preview_node_drain(config, name, uid).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn node_drainer(self) -> Result<NodeDrainer, String> {
        match self {
            Self::Approved(session) => Ok(session.node_drainer()),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                NodeDrainer::new(config).map_err(|error| error.to_string())
            }
        }
    }

    pub(super) fn pod_deleter(self) -> Result<PodDeleter, String> {
        match self {
            Self::Approved(session) => session.pod_deleter(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                PodDeleter::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn pod_evictor(self) -> Result<PodEvictor, String> {
        match self {
            Self::Approved(session) => session.pod_evictor(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                PodEvictor::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn configmap_editor(self) -> Result<ConfigMapEditor, String> {
        match self {
            Self::Approved(session) => session.configmap_editor(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                ConfigMapEditor::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn deployment_scaler(self) -> Result<DeploymentScaler, String> {
        match self {
            Self::Approved(session) => session.deployment_scaler(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                DeploymentScaler::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn deployment_restarter(self) -> Result<DeploymentRestarter, String> {
        match self {
            Self::Approved(session) => session.deployment_restarter(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                DeploymentRestarter::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn deployment_deleter(self) -> Result<DeploymentDeleter, String> {
        match self {
            Self::Approved(session) => session.deployment_deleter(),
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                DeploymentDeleter::new(config)
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn list_metrics(
        self,
        kind: MetricsKind,
    ) -> Result<Vec<ResourceMetric>, MetricsReadError> {
        match self {
            Self::Approved(session) => match kind {
                MetricsKind::Pod => session.list_pod_metrics().await,
                MetricsKind::Node => session.list_node_metrics().await,
            },
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(MetricsReadError::Config)?;
                match kind {
                    MetricsKind::Pod => list_pod_metrics(config).await,
                    MetricsKind::Node => list_node_metrics(config).await,
                }
            }
        }
        .map_err(MetricsReadError::Api)
    }

    pub(super) async fn discover(self) -> Result<DiscoveryCatalog, String> {
        match self {
            Self::Approved(session) => session.discover().await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                discover(config).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn list_objects(
        self,
        resource: &DiscoveredResource,
        all_namespaces: bool,
    ) -> Result<
        (
            Vec<GenericObjectSummary>,
            std::collections::HashMap<String, ObjectDisplayMeta>,
        ),
        ListFailure,
    > {
        match self {
            Self::Approved(session) => {
                if all_namespaces {
                    session
                        .list_objects_all_namespaces_with_display(resource)
                        .await
                } else {
                    session.list_objects_with_display(resource).await
                }
            }
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| ListFailure {
                        message: error.to_string(),
                        retryable: false,
                    })?;
                if all_namespaces {
                    list_objects_all_namespaces_with_display(config, resource).await
                } else {
                    list_objects_with_display(config, resource).await
                }
            }
        }
        .map_err(ListFailure::from)
    }

    pub(super) async fn watch_objects(
        self,
        resource: &DiscoveredResource,
        all_namespaces: bool,
        updates: watch::Sender<ObjectWatchState>,
    ) -> Result<(), Arc<ObjectWatchError>> {
        match self {
            Self::Approved(session) => {
                if all_namespaces {
                    session
                        .watch_objects_all_namespaces(resource, updates)
                        .await
                } else {
                    session.watch_objects(resource, updates).await
                }
            }
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|_| Arc::new(ObjectWatchError::Credentials))?;
                if all_namespaces {
                    watch_objects_all_namespaces(config, resource, updates).await
                } else {
                    watch_objects(config, resource, updates).await
                }
            }
        }
    }

    pub(super) async fn get_object_yaml(
        self,
        resource: &DiscoveredResource,
        object: &GenericObjectSummary,
    ) -> Result<String, String> {
        match self {
            Self::Approved(session) => session.get_object_yaml(resource, object).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let target_ns = object.namespace.as_deref().unwrap_or(&namespace);
                let config = kubeconfig
                    .select(Some(&context), Some(target_ns))
                    .map_err(|error| error.to_string())?;
                get_object_yaml(config, resource, object).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_flux(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<FluxSummary, String> {
        match self {
            Self::Approved(session) => session.describe_flux(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_flux(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_gateway_api(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<GatewayApiSummary, String> {
        match self {
            Self::Approved(session) => session.describe_gateway_api(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_gateway_api(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_argo_summary(
        self,
        resource: &DiscoveredResource,
        object: &GenericObjectSummary,
    ) -> Result<ArgoSummary, String> {
        match self {
            Self::Approved(session) => session.describe_argo_summary(resource, object).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_argo_summary(config, resource, object).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_admission_policy(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<AdmissionPolicySummary, String> {
        match self {
            Self::Approved(session) => session.describe_admission_policy(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_admission_policy(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_workload(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<WorkloadSummary, String> {
        match self {
            Self::Approved(session) => session.describe_workload(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_workload(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_dra(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<DraSummary, String> {
        match self {
            Self::Approved(session) => session.describe_dra(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_dra(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_pod(self, name: &str) -> Result<PodDetails, String> {
        match self {
            Self::Approved(session) => session.describe_pod(name).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_pod(config, name).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_cronjob(
        self,
        selected: &GenericObjectSummary,
    ) -> Result<CronJobDetails, String> {
        match self {
            Self::Approved(session) => session.describe_cronjob(selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_cronjob(config, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_deployment(
        self,
        name: &str,
        selection: Option<&DeploymentSelection>,
    ) -> Result<DeploymentDetails, String> {
        match self {
            Self::Approved(session) => match selection {
                Some(selection) => session.describe_selected_deployment(selection).await,
                None => session.describe_deployment(name).await,
            },
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                match selection {
                    Some(selection) => describe_selected_deployment(config, selection).await,
                    None => describe_deployment(config, name).await,
                }
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn deployment_log_sources(
        self,
        selection: &DeploymentSelection,
    ) -> Result<DeploymentLogSources, String> {
        match self {
            Self::Approved(session) => session.list_deployment_log_sources(selection).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                list_deployment_log_sources(config, selection).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_service(
        self,
        selected: &ServiceSummary,
    ) -> Result<ServiceDetails, String> {
        match self {
            Self::Approved(session) => session.describe_service(selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_service(config, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn stream_logs(
        self,
        name: &str,
        options: PodLogOptions,
        output: mpsc::Sender<String>,
    ) -> Result<(), String> {
        match self {
            Self::Approved(session) => session.stream_pod_logs(name, options, output).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                stream_pod_logs(config, name, options, output).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn namespace_allocations(
        self,
        source: &OpenCostService,
        window: AllocationWindow,
    ) -> Result<Vec<NamespaceAllocation>, String> {
        match self {
            Self::Approved(session) => session.namespace_allocations(source, window).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                namespace_allocations(config, source, window).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn list_pod_report_links(
        self,
        pod: &GenericObjectSummary,
    ) -> Result<PodReportLinks, String> {
        match self {
            Self::Approved(session) => session.list_pod_report_links(pod).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                list_pod_report_links(config, pod).await
            }
        }
        .map_err(|error| error.to_string())
    }

    pub(super) async fn describe_trivy_report(
        self,
        resource: &DiscoveredResource,
        selected: &GenericObjectSummary,
    ) -> Result<TrivyReportSummary, String> {
        match self {
            Self::Approved(session) => session.describe_trivy_report(resource, selected).await,
            Self::Static {
                kubeconfig,
                context,
                namespace,
            } => {
                let config = kubeconfig
                    .select(Some(&context), Some(&namespace))
                    .map_err(|error| error.to_string())?;
                describe_trivy_report(config, resource, selected).await
            }
        }
        .map_err(|error| error.to_string())
    }
}
