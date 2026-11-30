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

pub mod kubeconfig;
pub mod pod_details;
pub mod pod_logs;
pub mod pods;
pub mod resources;
