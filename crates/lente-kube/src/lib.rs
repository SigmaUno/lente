//! Headless Kubernetes backend for Lente.
//!
//! The app owns GPUI and composes Kubernetes, theme, and local model features.
//! Keep those features independent so the Kubernetes backend can be tested
//! without a display, theme, or model runtime.
//!
//! Return typed backend errors with operation context and preserve the cause
//! where it is safe to expose. Keep credentials out of diagnostics. The app
//! turns failures into actionable messages.
//!
//! The caller owns cancellation. Cancel work when its view closes or its
//! selection changes. Drop pending work where cancellation by drop is safe,
//! and signal spawned workers to exit. Treat cancellation as normal and
//! discard results from superseded requests.

pub mod admission_policy;
pub mod application_groups;
pub mod argo_application;
pub mod cluster_overview;
pub mod configmap_edit;
pub mod cronjob_details;
pub mod deployment_delete;
pub mod deployment_details;
pub mod deployment_logs;
pub mod deployment_restart;
pub mod deployment_scale;
pub mod discovery;
pub mod dra;
pub mod event_watch;
pub mod flux;
pub mod gateway_api;
pub mod generic_resources;
pub mod helm_inventory;
pub mod kubeconfig;
pub mod node_cordon;
pub mod node_drain;
pub mod node_inventory;
pub mod node_requests;
pub mod ollama;
pub mod opencost;
pub mod pod_delete;
pub mod pod_details;
pub mod pod_eviction;
pub mod pod_logs;
pub mod pod_session;
pub mod pod_trivy;
pub mod pod_watch;
pub mod pods;
pub mod port_forward;
pub mod prometheus_history;
pub mod pvc_usage;
pub mod resource_metrics;
pub mod resource_watch;
pub mod resources;
pub mod secret_metadata;
pub mod service_details;
mod service_proxy;
pub mod session;
pub mod trivy_report;
pub mod watch_cache;
mod watch_stream;
pub mod workload_summary;
mod ws_channel;
