use gpui_kit::component::{StyledExt, alert::Alert};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    node_requests::{NodePodRequestsError, NodeResourceRequests, ScheduledPodRequests},
    resources::valid_resource_uid,
};

use super::NodeView;
use crate::browser::{
    Browser, BrowserView, loading,
    metrics::{mebibytes, millicores},
    run_on_tokio,
};

#[derive(Default)]
pub(in crate::browser) struct NodeRequests {
    revision: u64,
    selection: Option<Selection>,
    request: Option<Task<()>>,
}

struct Selection {
    context: String,
    name: String,
    uid: String,
    result: Option<Result<NodeResourceRequests, String>>,
}

impl Selection {
    fn is_current(&self, context: Option<&str>, view: &BrowserView) -> bool {
        context == Some(self.context.as_str()) && contains_node(view, &self.name, &self.uid)
    }
}

fn contains_node(view: &BrowserView, name: &str, uid: &str) -> bool {
    matches!(view, BrowserView::Nodes(NodeView::Rows(nodes))
        if nodes.iter().any(|node| node.name == name && node.uid == uid))
}

impl NodeRequests {
    pub(in crate::browser) fn revision(&self) -> u64 {
        self.revision
    }

    pub(in crate::browser) fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.selection = None;
    }

    pub(in crate::browser) fn retain_current(&mut self, context: Option<&str>, view: &BrowserView) {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| !selection.is_current(context, view))
        {
            self.clear();
        }
    }

    fn begin(
        &mut self,
        revision: u64,
        context: &str,
        name: &str,
        uid: &str,
        view: &BrowserView,
    ) -> Option<u64> {
        if self.revision != revision || !valid_resource_uid(uid) || !contains_node(view, name, uid)
        {
            return None;
        }
        self.clear();
        self.selection = Some(Selection {
            context: context.into(),
            name: name.into(),
            uid: uid.into(),
            result: None,
        });
        Some(self.revision)
    }

    fn complete(
        &mut self,
        revision: u64,
        context: Option<&str>,
        view: &BrowserView,
        result: Result<NodeResourceRequests, String>,
    ) -> bool {
        let Some(selection) = &mut self.selection else {
            return false;
        };
        if self.revision != revision || !selection.is_current(context, view) {
            return false;
        }
        self.request = None;
        selection.result = Some(result.and_then(|result| {
            if result.name == selection.name && result.uid == selection.uid {
                Ok(result)
            } else {
                Err("The response did not match the selected Node. Refresh the inventory.".into())
            }
        }));
        true
    }

    pub(in crate::browser) fn panel(&self) -> Option<(String, AnyElement, &'static str)> {
        let selection = self.selection.as_ref()?;
        let body = match &selection.result {
            None => loading("Loading Node resource requests…"),
            Some(Err(error)) => Alert::error("node-requests-unavailable", error.clone())
                .title("Could not load Node resource requests")
                .into_any_element(),
            Some(Ok(result)) => render_result(result),
        };
        let content = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().font_semibold().child("Node resource requests"))
            .child(format!(
                "Context {} · Cluster scope · UID {}",
                selection.context, selection.uid
            ))
            .child(body);
        Some((
            selection.name.clone(),
            content.into_any_element(),
            "Close resource requests",
        ))
    }
}

fn render_result(result: &NodeResourceRequests) -> AnyElement {
    let allocatable = result.allocatable;
    let declared = match scheduled_label(&result.scheduled_requests) {
        Ok(label) => div().child(label).into_any_element(),
        Err(error) => Alert::warning("node-pod-requests-unavailable", error)
            .title("Scheduled Pod requests unavailable")
            .into_any_element(),
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().font_semibold().child("Allocatable"))
        .child(resource_label(
            allocatable.cpu_nanocores,
            allocatable.memory_bytes,
        ))
        .child(
            div()
                .font_semibold()
                .child("Declared scheduled Pod requests"),
        )
        .child(declared)
        .child("Actual resource usage is shown in Metrics.")
        .into_any_element()
}

fn resource_label(cpu: Option<u64>, memory: Option<u64>) -> String {
    let cpu = cpu.map_or_else(
        || "unreported".into(),
        |value| format!("{} mCPU", millicores(value)),
    );
    let memory = memory.map_or_else(
        || "unreported".into(),
        |value| format!("{} MiB", mebibytes(value)),
    );
    format!("CPU {cpu} · Memory {memory}")
}

fn scheduled_label(
    requests: &Result<ScheduledPodRequests, NodePodRequestsError>,
) -> Result<String, String> {
    requests
        .as_ref()
        .map(|requests| {
            format!(
                "{} Pods · {}",
                requests.pods,
                resource_label(Some(requests.cpu_nanocores), Some(requests.memory_bytes)),
            )
        })
        .map_err(ToString::to_string)
}

impl Browser {
    pub(super) fn open_node_requests(
        &mut self,
        revision: u64,
        name: &str,
        uid: &str,
        cx: &mut Context<Self>,
    ) {
        if self.node_actions.locked() {
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        let Some(revision) =
            self.node_requests
                .begin(revision, access.context_name(), name, uid, &self.view)
        else {
            return;
        };
        self.node_actions.clear();
        let (name, uid) = (name.to_owned(), uid.to_owned());
        let response = run_on_tokio(self.runtime.handle(), async move {
            access.node_resource_requests(&name, &uid).await
        });
        self.node_requests.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.node_requests.complete(
                    revision,
                    this.context.as_deref(),
                    &this.view,
                    result,
                ) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        node_inventory::{NodeReadyState, NodeSummary},
        node_requests::{
            NodeAllocatable, NodePodRequestsError, NodeResourceRequests, ScheduledPodRequests,
        },
    };

    use super::{BrowserView, NodeRequests, NodeView, resource_label, scheduled_label};

    fn inventory(nodes: &[(&str, &str)]) -> BrowserView {
        BrowserView::Nodes(NodeView::Rows(
            nodes
                .iter()
                .map(|(name, uid)| NodeSummary {
                    name: (*name).into(),
                    uid: (*uid).into(),
                    ready: NodeReadyState::Ready,
                    schedulable: true,
                    kubelet_version: None,
                    operating_system: None,
                    architecture: None,
                    region: None,
                    zone: None,
                    node_pool: None,
                })
                .collect(),
        ))
    }

    fn result(name: &str, uid: &str) -> NodeResourceRequests {
        NodeResourceRequests {
            name: name.into(),
            uid: uid.into(),
            allocatable: NodeAllocatable {
                cpu_nanocores: Some(2_500_000_000),
                memory_bytes: None,
            },
            scheduled_requests: Err(NodePodRequestsError::Forbidden),
        }
    }

    #[test]
    fn node_requests_reject_late_results_after_selection_context_close_and_removal() {
        let mut requests = NodeRequests::default();
        let nodes = inventory(&[("first", "uid-1"), ("second", "uid-2")]);
        assert!(requests.panel().is_none());
        assert!(
            requests
                .begin(requests.revision(), "context-a", "first", "wrong", &nodes)
                .is_none()
        );

        let first = requests
            .begin(requests.revision(), "context-a", "first", "uid-1", &nodes)
            .unwrap();
        let second = requests
            .begin(requests.revision(), "context-a", "second", "uid-2", &nodes)
            .unwrap();
        assert!(!requests.complete(
            first,
            Some("context-a"),
            &nodes,
            Ok(result("first", "uid-1"))
        ));
        assert!(!requests.complete(
            second,
            Some("context-b"),
            &nodes,
            Ok(result("second", "uid-2"))
        ));
        requests.retain_current(Some("context-b"), &nodes);
        assert!(requests.panel().is_none());
        assert!(!requests.complete(
            second,
            Some("context-b"),
            &nodes,
            Ok(result("second", "uid-2"))
        ));

        let removed = requests
            .begin(requests.revision(), "context-b", "second", "uid-2", &nodes)
            .unwrap();
        requests.retain_current(Some("context-b"), &inventory(&[("second", "new-uid")]));
        assert!(requests.panel().is_none());
        assert!(!requests.complete(
            removed,
            Some("context-b"),
            &nodes,
            Ok(result("second", "uid-2"))
        ));

        let closed = requests
            .begin(requests.revision(), "context-b", "second", "uid-2", &nodes)
            .unwrap();
        requests.clear();
        assert!(!requests.complete(
            closed,
            Some("context-b"),
            &nodes,
            Ok(result("second", "uid-2"))
        ));

        let left_view = requests
            .begin(requests.revision(), "context-b", "second", "uid-2", &nodes)
            .unwrap();
        requests.retain_current(Some("context-b"), &BrowserView::Generic);
        assert!(requests.panel().is_none());
        assert!(!requests.complete(
            left_view,
            Some("context-b"),
            &nodes,
            Ok(result("second", "uid-2"))
        ));
    }

    #[test]
    fn node_requests_render_values_keep_missing_zero_and_partial_errors_distinct() {
        let mut requests = NodeRequests::default();
        let nodes = inventory(&[("worker", "worker-uid")]);
        let revision = requests
            .begin(
                requests.revision(),
                "context",
                "worker",
                "worker-uid",
                &nodes,
            )
            .unwrap();
        assert!(requests.complete(
            revision,
            Some("context"),
            &nodes,
            Ok(result("worker", "replacement"))
        ));
        assert!(
            requests
                .selection
                .as_ref()
                .unwrap()
                .result
                .as_ref()
                .unwrap()
                .is_err()
        );

        let revision = requests
            .begin(
                requests.revision(),
                "context",
                "worker",
                "worker-uid",
                &nodes,
            )
            .unwrap();
        assert!(requests.complete(
            revision,
            Some("context"),
            &nodes,
            Ok(result("worker", "worker-uid"))
        ));
        let displayed = requests.selection.unwrap().result.unwrap().unwrap();
        assert_eq!(
            resource_label(
                displayed.allocatable.cpu_nanocores,
                displayed.allocatable.memory_bytes
            ),
            "CPU 2500 mCPU · Memory unreported"
        );
        assert!(
            scheduled_label(&displayed.scheduled_requests)
                .unwrap_err()
                .contains("list pods at cluster scope")
        );
        assert!(
            scheduled_label(&Err(NodePodRequestsError::Incomplete))
                .unwrap_err()
                .contains("incomplete")
        );
        assert_eq!(
            resource_label(None, Some(0)),
            "CPU unreported · Memory 0.00 MiB"
        );
        assert_eq!(
            scheduled_label(&Ok(ScheduledPodRequests {
                pods: 0,
                cpu_nanocores: 0,
                memory_bytes: 0
            }))
            .unwrap(),
            "0 Pods · CPU 0 mCPU · Memory 0.00 MiB"
        );
        assert_eq!(
            scheduled_label(&Ok(ScheduledPodRequests {
                pods: 2,
                cpu_nanocores: 1,
                memory_bytes: 1
            }))
            .unwrap(),
            "2 Pods · CPU 0.000001 mCPU · Memory <0.01 MiB"
        );
    }
}
