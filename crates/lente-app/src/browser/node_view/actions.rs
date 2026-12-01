use gpui_kit::component::{StyledExt, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    node_cordon::{CordonReview, CordonSnapshot, NodeCordonError, NodeCordoner},
    node_inventory::NodeSummary,
    resources::valid_resource_uid,
};

use super::{NodeView, scheduling_label};
use crate::browser::{Browser, BrowserView, run_on_tokio};

mod drain;

#[derive(Clone)]
pub(super) struct Target {
    name: String,
    uid: String,
    proposed_unschedulable: bool,
}

impl Target {
    pub(super) fn from_row(node: &NodeSummary) -> Option<Self> {
        valid_resource_uid(&node.uid).then(|| Self {
            name: node.name.clone(),
            uid: node.uid.clone(),
            proposed_unschedulable: node.schedulable,
        })
    }

    fn matches(&self, node: &NodeSummary) -> bool {
        self.name == node.name && self.uid == node.uid
    }
}

struct Reviewed {
    cordoner: NodeCordoner,
    review: CordonReview,
}

enum Phase {
    Previewing,
    Reviewing(Box<Reviewed>),
    Applying,
    Applied,
    Failed(String),
    Unconfirmed,
    Drain(drain::DrainPhase),
}

impl Phase {
    fn requires_refresh_or_result(&self) -> bool {
        matches!(self, Self::Applying | Self::Unconfirmed)
    }

    fn from_apply(
        result: &Result<
            Result<CordonSnapshot, NodeCordonError>,
            tokio::sync::oneshot::error::RecvError,
        >,
    ) -> Self {
        match result {
            Ok(Ok(_)) => Self::Applied,
            Ok(Err(NodeCordonError::ApplyUnconfirmed)) | Err(_) => Self::Unconfirmed,
            Ok(Err(error)) => Self::Failed(error.to_string()),
        }
    }
}

struct Selection {
    target: Target,
    context: String,
    phase: Phase,
}

#[derive(Default)]
pub(in crate::browser) struct NodeActions {
    revision: u64,
    selection: Option<Selection>,
    request: Option<Task<()>>,
}

impl NodeActions {
    pub(in crate::browser) fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.selection = None;
    }

    pub(in crate::browser) fn applying(&self) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            matches!(
                selection.phase,
                Phase::Applying | Phase::Drain(drain::DrainPhase::Applying(_))
            )
        })
    }

    pub(in crate::browser) fn drain_scope_locked(&self) -> bool {
        self.selection.as_ref().is_some_and(
            |selection| matches!(&selection.phase, Phase::Drain(phase) if phase.scope_locked()),
        )
    }

    pub(in crate::browser) fn locked(&self) -> bool {
        self.drain_scope_locked()
            || self
                .selection
                .as_ref()
                .is_some_and(|selection| selection.phase.requires_refresh_or_result())
    }

    fn can_preview(&self, revision: u64) -> bool {
        self.revision == revision && !self.locked()
    }

    pub(in crate::browser) fn revision(&self) -> u64 {
        self.revision
    }

    pub(in crate::browser) fn panel(
        &self,
        config_changing: bool,
        cx: &Context<Browser>,
    ) -> Option<(String, AnyElement, &'static str)> {
        let selection = self.selection.as_ref()?;
        let revision = self.revision;
        let content = match &selection.phase {
            Phase::Drain(phase) => drain::render(phase, &selection.context, revision, config_changing, cx),
            Phase::Previewing => div()
                .id("node-preview-status")
                .role(Role::Status)
                .child("Reading Node and requesting server dry run…")
                .into_any_element(),
            Phase::Reviewing(reviewed) => {
                let before = reviewed.review.before();
                let after = reviewed.review.previewed();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().font_semibold().child("Server dry-run review"))
                    .child(format!("Context {:?} · Node {}", selection.context, before.name))
                    .child(format!("UID {}", before.uid))
                    .child(format!("Resource version {}", before.resource_version))
                    .child(format!("Current scheduling · {}", scheduling_label(!before.unschedulable)))
                    .child(format!("Reviewed scheduling · {}", scheduling_label(!after.unschedulable)))
                    .child("Existing pods are left running.")
                    .child(
                        Button::new("apply-node-scheduling")
                            .label(if after.unschedulable { "Apply cordon" } else { "Apply uncordon" })
                            .on_click(cx.listener(move |this, _, _, cx| this.apply_node_review(revision, cx))),
                    )
                    .into_any_element()
            }
            Phase::Applying => div()
                .id("node-applying-status")
                .role(Role::Status)
                .child("Applying reviewed Node scheduling change…")
                .into_any_element(),
            Phase::Applied => Alert::info(
                "node-action-applied",
                format!("The Node is now {}.", scheduling_label(!selection.target.proposed_unschedulable).to_lowercase()),
            )
            .title("Scheduling change applied")
            .into_any_element(),
            Phase::Failed(message) => Alert::error("node-action-failed", message.clone())
                .title("Node scheduling change failed")
                .into_any_element(),
            Phase::Unconfirmed => Alert::warning(
                "node-action-unconfirmed",
                "The change may have been applied. Refresh the Nodes inventory before reviewing another change.",
            )
            .title("Apply unconfirmed")
            .into_any_element(),
        };
        Some((
            selection.target.name.clone(),
            div()
                .id("node-action-panel")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(content)
                .into_any_element(),
            "Close Node actions",
        ))
    }
}

impl Browser {
    pub(super) fn preview_node(&mut self, revision: u64, target: Target, cx: &mut Context<Self>) {
        if !self.node_actions.can_preview(revision)
            || !matches!(&self.view, BrowserView::Nodes(NodeView::Rows(nodes))
                if nodes.iter().any(|node| target.matches(node) && node.schedulable == target.proposed_unschedulable))
        {
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        self.node_requests.clear();
        self.node_actions.clear();
        let revision = self.node_actions.revision;
        self.node_actions.selection = Some(Selection {
            target: target.clone(),
            context: access.context_name().to_owned(),
            phase: Phase::Previewing,
        });
        let response = run_on_tokio(self.runtime.handle(), async move {
            let cordoner = access.node_cordoner()?;
            let read = cordoner
                .read(&target.name, &target.uid)
                .await
                .map_err(|error| error.to_string())?;
            let review = cordoner
                .preview(read, target.proposed_unschedulable)
                .await
                .map_err(|error| match error {
                    NodeCordonError::NoChange => format!("{error} Refresh the Nodes inventory."),
                    error => error.to_string(),
                })?;
            Ok(Reviewed { cordoner, review })
        });
        self.node_actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.node_actions.revision == revision
                    && let Some(selection) = this.node_actions.selection.as_mut()
                {
                    selection.phase = match result {
                        Ok(Ok(reviewed)) => Phase::Reviewing(Box::new(reviewed)),
                        Ok(Err(message)) => Phase::Failed(message),
                        Err(_) => Phase::Failed("The preview request ended unexpectedly.".into()),
                    };
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn apply_node_review(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.node_actions.revision != revision {
            return;
        }
        let Some(selection) = self.node_actions.selection.as_mut() else {
            return;
        };
        if self.context.as_deref() != Some(&selection.context)
            || !matches!(selection.phase, Phase::Reviewing(_))
            || !matches!(&self.view, BrowserView::Nodes(NodeView::Rows(nodes))
                if nodes.iter().any(|node| selection.target.matches(node)))
        {
            return;
        }
        let Phase::Reviewing(reviewed) = std::mem::replace(&mut selection.phase, Phase::Applying)
        else {
            return;
        };
        let Reviewed { cordoner, review } = *reviewed;
        let response = run_on_tokio(self.runtime.handle(), async move {
            cordoner.apply(review).await
        });
        self.node_actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.node_actions.revision == revision
                    && let Some(selection) = this.node_actions.selection.as_mut()
                {
                    selection.phase = Phase::from_apply(&result);
                    if let Ok(Ok(snapshot)) = result
                        && let BrowserView::Nodes(NodeView::Rows(nodes)) = &mut this.view
                        && let Some(node) =
                            nodes.iter_mut().find(|node| selection.target.matches(node))
                    {
                        node.schedulable = !snapshot.unschedulable;
                    }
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
        node_cordon::NodeCordonError,
        node_inventory::{NodeReadyState, NodeSummary},
    };

    use super::{NodeActions, Phase, Selection, Target};

    fn node(uid: &str, schedulable: bool) -> NodeSummary {
        NodeSummary {
            name: "worker-1".into(),
            uid: uid.into(),
            ready: NodeReadyState::Ready,
            schedulable,
            kubelet_version: None,
            operating_system: None,
            architecture: None,
            region: None,
            zone: None,
            node_pool: None,
        }
    }

    #[test]
    fn selects_exact_uid_and_proposes_the_opposite_scheduling_state() {
        assert!(Target::from_row(&node("", true)).is_none());
        assert!(Target::from_row(&node("uid with spaces", true)).is_none());
        for schedulable in [true, false] {
            let row = node("uid-1", schedulable);
            let target = Target::from_row(&row).unwrap();
            assert_eq!(target.proposed_unschedulable, schedulable);
            assert!(target.matches(&row));
            assert!(!target.matches(&node("replacement", schedulable)));
        }
    }

    #[tokio::test]
    async fn unconfirmed_apply_blocks_actions_until_refresh_and_invalidates_old_clicks() {
        let mut actions = NodeActions::default();
        let revision = actions.revision();
        let target = Target::from_row(&node("uid-1", true)).unwrap();
        assert!(actions.can_preview(revision));
        let (reply, response) = tokio::sync::oneshot::channel();
        drop(reply);
        for failure in [Ok(Err(NodeCordonError::ApplyUnconfirmed)), response.await] {
            actions.selection = Some(Selection {
                target: target.clone(),
                context: "fixture".into(),
                phase: Phase::from_apply(&failure),
            });
            assert!(actions.locked());
            assert!(!actions.applying());
            assert!(!actions.can_preview(actions.revision()));
            actions.clear();
            assert!(actions.selection.is_none());
            assert!(actions.can_preview(actions.revision()));
        }
        assert!(!actions.can_preview(revision));
        assert!(
            !Phase::from_apply(&Ok(Err(NodeCordonError::Conflict))).requires_refresh_or_result()
        );
    }
}
