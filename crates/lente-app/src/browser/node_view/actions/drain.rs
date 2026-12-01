use gpui_kit::component::{
    Disableable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    node_drain::{
        BlockedDrainPod, DrainOutcome, DrainPod, DrainPreview, DrainReview, DrainStop,
        NodeDrainError, NodeDrainer,
    },
    pod_eviction::PodEvictionError,
};

use super::{
    Browser, BrowserView, NodeActions, NodeView, Phase, Selection, Target, run_on_tokio,
    scheduling_label,
};

pub(super) enum DrainPhase {
    Loading,
    Ready(DrainPreview),
    Reviewing,
    Reviewed(Box<ReviewedDrain>),
    Applying(DrainPreview),
    Finished(Box<DrainOutcome>),
    Unconfirmed(DrainPreview),
    Failed(String),
}

pub(super) struct ReviewedDrain {
    drainer: NodeDrainer,
    review: DrainReview,
}

impl DrainPhase {
    pub(super) fn scope_locked(&self) -> bool {
        matches!(self, Self::Applying(_)) || self.uncertain()
    }

    fn uncertain(&self) -> bool {
        match self {
            Self::Unconfirmed(_) => true,
            Self::Finished(outcome) => matches!(
                outcome.stop,
                Some(DrainStop::Pod {
                    error: PodEvictionError::ApplyUnconfirmed,
                    ..
                })
            ),
            _ => false,
        }
    }
}

impl Browser {
    pub(in crate::browser::node_view) fn preview_node_drain(
        &mut self,
        revision: u64,
        target: Target,
        cx: &mut Context<Self>,
    ) {
        if !self.node_actions.can_preview(revision)
            || !matches!(&self.view, BrowserView::Nodes(NodeView::Rows(nodes))
                if nodes.iter().any(|node| target.matches(node)))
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
            phase: Phase::Drain(DrainPhase::Loading),
        });
        let response = run_on_tokio(self.runtime.handle(), async move {
            access.preview_node_drain(&target.name, &target.uid).await
        });
        self.node_actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The preview request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this
                    .node_actions
                    .finish_drain(revision, this.context.as_deref(), result)
                {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn review_node_drain(&mut self, revision: u64, cx: &mut Context<Self>) {
        if !self.drain_selection_is_current(revision) {
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        let Some(selection) = &mut self.node_actions.selection else {
            return;
        };
        let Phase::Drain(DrainPhase::Ready(plan)) = &selection.phase else {
            return;
        };
        if !plan.unschedulable || plan.eligible.is_empty() {
            return;
        }
        let plan = plan.clone();
        selection.phase = Phase::Drain(DrainPhase::Reviewing);
        let response = run_on_tokio(self.runtime.handle(), async move {
            let drainer = access.node_drainer()?;
            let review = drainer
                .review(&plan.node_name, &plan.node_uid)
                .await
                .map_err(|error| error.to_string())?;
            verify_review(&plan, review.plan())?;
            Ok(ReviewedDrain { drainer, review })
        });
        self.node_actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The review request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.drain_selection_is_current(revision)
                    && let Some(selection) = this.node_actions.selection.as_mut()
                    && matches!(selection.phase, Phase::Drain(DrainPhase::Reviewing))
                {
                    selection.phase = Phase::Drain(match result {
                        Ok(reviewed) => DrainPhase::Reviewed(Box::new(reviewed)),
                        Err(error) => DrainPhase::Failed(error),
                    });
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn confirm_node_drain(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.config_task.is_some() || !self.drain_selection_is_current(revision) {
            return;
        }
        let Some(selection) = self.node_actions.selection.as_mut() else {
            return;
        };
        let Phase::Drain(DrainPhase::Reviewed(reviewed)) = &selection.phase else {
            return;
        };
        let applying = Phase::Drain(DrainPhase::Applying(reviewed.review.plan().clone()));
        let Phase::Drain(DrainPhase::Reviewed(reviewed)) =
            std::mem::replace(&mut selection.phase, applying)
        else {
            return;
        };
        let ReviewedDrain { drainer, review } = *reviewed;
        let response = run_on_tokio(
            self.runtime.handle(),
            async move { drainer.apply(review).await },
        );
        self.node_actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.node_actions.finish_drain_apply(revision, result) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn drain_selection_is_current(&self, revision: u64) -> bool {
        self.node_actions.can_preview(revision)
            && self
                .node_actions
                .selection
                .as_ref()
                .is_some_and(|selection| {
                    self.context.as_deref() == Some(selection.context.as_str())
                        && matches!(&self.view, BrowserView::Nodes(NodeView::Rows(nodes))
                        if nodes.iter().any(|node| selection.target.matches(node)))
                })
    }

    fn acknowledge_drain_uncertainty(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.node_actions.revision == revision
            && self.node_actions.selection.as_ref().is_some_and(
                |selection| matches!(&selection.phase, Phase::Drain(phase) if phase.uncertain()),
            )
        {
            self.node_actions.clear();
            self.refresh(cx);
        }
    }
}

fn verify_review(preview: &DrainPreview, reviewed: &DrainPreview) -> Result<(), String> {
    if preview.unschedulable && !preview.eligible.is_empty() && preview == reviewed {
        Ok(())
    } else {
        Err("The drain plan changed. Preview the Node again before confirming.".into())
    }
}

impl NodeActions {
    fn finish_drain_apply(
        &mut self,
        revision: u64,
        result: Option<Result<DrainOutcome, NodeDrainError>>,
    ) -> bool {
        let Some(selection) = &mut self.selection else {
            return false;
        };
        if self.revision != revision {
            return false;
        }
        let Phase::Drain(DrainPhase::Applying(plan)) = &selection.phase else {
            return false;
        };
        selection.phase = Phase::Drain(match result {
            Some(Ok(outcome))
                if outcome.node_name == plan.node_name && outcome.node_uid == plan.node_uid =>
            {
                DrainPhase::Finished(Box::new(outcome))
            }
            Some(Err(NodeDrainError::ScopeMismatch)) => {
                DrainPhase::Failed(NodeDrainError::ScopeMismatch.to_string())
            }
            _ => DrainPhase::Unconfirmed(plan.clone()),
        });
        true
    }

    fn finish_drain(
        &mut self,
        revision: u64,
        context: Option<&str>,
        result: Result<DrainPreview, String>,
    ) -> bool {
        let Some(selection) = &mut self.selection else {
            return false;
        };
        if self.revision != revision
            || context != Some(selection.context.as_str())
            || !matches!(selection.phase, Phase::Drain(DrainPhase::Loading))
        {
            return false;
        }
        selection.phase = Phase::Drain(match result {
            Ok(preview)
                if preview.node_name == selection.target.name
                    && preview.node_uid == selection.target.uid =>
            {
                DrainPhase::Ready(preview)
            }
            Ok(_) => DrainPhase::Failed("The preview did not match the selected Node.".into()),
            Err(error) => DrainPhase::Failed(error),
        });
        true
    }
}

pub(super) fn render(
    phase: &DrainPhase,
    context: &str,
    revision: u64,
    config_changing: bool,
    cx: &Context<Browser>,
) -> AnyElement {
    match phase {
        DrainPhase::Loading => status("node-drain-preview-loading", "Reading Node and related Pods…"),
        DrainPhase::Reviewing => status("node-drain-review-loading", "Checking that the cordoned Node and Pod plan match the preview…"),
        DrainPhase::Failed(error) => Alert::error("node-drain-preview-error", error.clone())
            .title("Drain unavailable")
            .into_any_element(),
        DrainPhase::Ready(preview) => plan_panel("Read-only drain preview", preview, context)
            .when(!preview.unschedulable, |view| view.child("Cordon this Node before reviewing eviction."))
            .child(
                Button::new("review-node-drain")
                    .label("Review drain")
                    .disabled(!preview.unschedulable || preview.eligible.is_empty())
                    .on_click(cx.listener(move |this, _, _, cx| this.review_node_drain(revision, cx))),
            )
            .into_any_element(),
        DrainPhase::Reviewed(reviewed) => plan_panel("Reviewed drain", reviewed.review.plan(), context)
            .child("Confirm eviction of the listed eligible Pods. Blocked resident Pods will remain.")
            .child(
                Button::new("confirm-node-drain")
                    .label("Confirm drain")
                    .danger()
                    .disabled(config_changing)
                    .on_click(cx.listener(move |this, _, _, cx| this.confirm_node_drain(revision, cx))),
            )
            .into_any_element(),
        DrainPhase::Applying(plan) => identity("Applying reviewed drain", context, &plan.node_name, &plan.node_uid)
            .child(status("node-drain-applying", "Processing reviewed evictions. Scope and close controls are paused until the result is available."))
            .into_any_element(),
        DrainPhase::Finished(outcome) => {
            let panel = identity("Drain eviction results", context, &outcome.node_name, &outcome.node_uid)
                .when_some(outcome.stop.as_ref(), |view, stop| view.child(stop_alert(stop)))
                .child(pod_list("Accepted evictions", "No evictions were confirmed accepted.", &outcome.accepted))
                .when(!outcome.accepted.is_empty(), |view| view.child("Accepted Pods may still be terminating."))
                .child(pod_list("Remaining eligible Pods", "No eligible Pods remain in the reviewed plan.", &outcome.remaining))
                .child(blocked_list(&outcome.reviewed_blocked));
            panel.when(phase.uncertain(), |view| view.child(acknowledge_button(revision, cx))).into_any_element()
        }
        DrainPhase::Unconfirmed(plan) => identity("Drain outcome unconfirmed", context, &plan.node_name, &plan.node_uid)
            .child(Alert::warning("node-drain-unconfirmed", "The operation result was lost. Some reviewed Pods may have been evicted. Check their current state before reviewing another drain."))
            .child(pod_list("Pods with unconfirmed outcomes", "No eligible Pods.", &plan.eligible))
            .child(blocked_list(&plan.blocked))
            .child(acknowledge_button(revision, cx))
            .into_any_element(),
    }
}

fn status(id: &'static str, message: &'static str) -> AnyElement {
    div()
        .id(id)
        .role(Role::Status)
        .child(message)
        .into_any_element()
}

fn identity(title: &'static str, context: &str, name: &str, uid: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(div().font_semibold().child(title))
        .child(format!("Context {context:?} · Node {name}"))
        .child(format!("UID {uid}"))
}

fn plan_panel(title: &'static str, preview: &DrainPreview, context: &str) -> Div {
    identity(title, context, &preview.node_name, &preview.node_uid)
        .child(format!(
            "Scheduling · {}",
            scheduling_label(!preview.unschedulable)
        ))
        .child(Alert::info("node-drain-pdb-notice", preview.pdb_notice))
        .child(pod_list(
            "Eligible Pods",
            "No eligible Pods.",
            &preview.eligible,
        ))
        .child(blocked_list(&preview.blocked))
}

fn pod_label(pod: &DrainPod) -> String {
    format!("{}/{} · UID {}", pod.namespace, pod.name, pod.uid)
}

fn pod_list(title: &'static str, empty: &'static str, pods: &[DrainPod]) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .font_semibold()
                .child(format!("{title} ({})", pods.len())),
        )
        .when(pods.is_empty(), |view| view.child(empty))
        .children(pods.iter().map(|pod| div().child(pod_label(pod))))
}

fn blocked_list(blocked: &[BlockedDrainPod]) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_semibold()
                .child(format!("Blocked resident Pods ({})", blocked.len())),
        )
        .when(blocked.is_empty(), |view| view.child("No blocked Pods."))
        .children(blocked.iter().map(|row| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().font_semibold().child(pod_label(&row.pod)))
                .children(
                    row.reasons
                        .iter()
                        .map(|reason| div().pl_3().child(reason.to_string())),
                )
        }))
}

fn stop_alert(stop: &DrainStop) -> impl IntoElement {
    let (title, message) = match stop {
        DrainStop::Plan(error) => ("Drain stopped", error.to_string()),
        DrainStop::Pod {
            pod,
            error: PodEvictionError::ApplyUnconfirmed,
        } => (
            "Eviction outcome unconfirmed",
            format!(
                "Check the current state of {} before reviewing another drain.",
                pod_label(pod)
            ),
        ),
        DrainStop::Pod { pod, error } => ("Drain stopped", format!("{} · {error}", pod_label(pod))),
    };
    Alert::warning("node-drain-stop", message).title(title)
}

fn acknowledge_button(revision: u64, cx: &Context<Browser>) -> Button {
    Button::new("acknowledge-node-drain-uncertainty")
        .label("Acknowledge and refresh")
        .on_click(
            cx.listener(move |this, _, _, cx| this.acknowledge_drain_uncertainty(revision, cx)),
        )
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        node_drain::{
            BlockedDrainPod, DrainBlockReason, DrainOutcome, DrainPod, DrainPreview, DrainStop,
        },
        pod_eviction::PodEvictionError,
    };

    use super::{DrainPhase, NodeActions, Phase, Selection, Target, verify_review};

    fn loading_actions() -> NodeActions {
        NodeActions {
            selection: Some(Selection {
                target: Target {
                    name: "worker".into(),
                    uid: "current".into(),
                    proposed_unschedulable: true,
                },
                context: "fixture-context".into(),
                phase: Phase::Drain(DrainPhase::Loading),
            }),
            ..NodeActions::default()
        }
    }

    fn empty_preview() -> DrainPreview {
        DrainPreview {
            node_name: "worker".into(),
            node_uid: "current".into(),
            unschedulable: false,
            eligible: Vec::new(),
            blocked: Vec::new(),
            pdb_notice: "Kubernetes enforces PodDisruptionBudgets during eviction.",
        }
    }

    fn reviewed_plan() -> DrainPreview {
        DrainPreview {
            unschedulable: true,
            eligible: vec![
                DrainPod {
                    namespace: "first".into(),
                    name: "pod".into(),
                    uid: "first-uid".into(),
                },
                DrainPod {
                    namespace: "second".into(),
                    name: "pod".into(),
                    uid: "second-uid".into(),
                },
            ],
            blocked: vec![BlockedDrainPod {
                pod: DrainPod {
                    namespace: "first".into(),
                    name: "blocked".into(),
                    uid: "blocked-uid".into(),
                },
                reasons: vec![DrainBlockReason::LocalEphemeralData],
            }],
            ..empty_preview()
        }
    }

    #[test]
    fn reviewing_requires_the_same_cordoned_node_and_exact_eligible_and_blocked_pods() {
        let preview = reviewed_plan();
        assert!(verify_review(&preview, &preview.clone()).is_ok());
        let mut changed = preview.clone();
        changed.eligible[0].uid = "replacement".into();
        assert!(verify_review(&preview, &changed).is_err());
        let mut changed = preview.clone();
        changed.blocked.clear();
        assert!(verify_review(&preview, &changed).is_err());
        let mut changed = preview.clone();
        changed.node_uid = "replacement".into();
        assert!(verify_review(&preview, &changed).is_err());
        let mut changed = preview.clone();
        changed.unschedulable = false;
        assert!(verify_review(&changed, &changed).is_err());
        let mut changed = preview;
        changed.eligible.clear();
        assert!(verify_review(&changed, &changed).is_err());
    }

    #[test]
    fn applying_and_uncertain_results_lock_scope_and_close_while_known_partial_results_do_not() {
        for (error, uncertain) in [
            (PodEvictionError::ApplyUnconfirmed, true),
            (PodEvictionError::DisruptionBudget, false),
        ] {
            let mut actions = loading_actions();
            let plan = reviewed_plan();
            let revision = actions.revision();
            actions.selection.as_mut().unwrap().phase =
                Phase::Drain(DrainPhase::Applying(plan.clone()));
            assert!(actions.applying() && actions.locked() && actions.drain_scope_locked());
            assert!(!actions.can_preview(revision));
            assert!(!actions.finish_drain_apply(revision.wrapping_add(1), None));
            let outcome = DrainOutcome {
                node_name: plan.node_name,
                node_uid: plan.node_uid,
                accepted: vec![plan.eligible[0].clone()],
                remaining: vec![plan.eligible[1].clone()],
                reviewed_blocked: plan.blocked,
                stop: Some(DrainStop::Pod {
                    pod: plan.eligible[1].clone(),
                    error,
                }),
            };
            assert!(actions.finish_drain_apply(revision, Some(Ok(outcome))));
            assert!(!actions.applying());
            assert_eq!(actions.locked(), uncertain);
            assert_eq!(actions.drain_scope_locked(), uncertain);
            assert!(!actions.finish_drain_apply(revision, None));
            let Phase::Drain(DrainPhase::Finished(outcome)) = actions.selection.unwrap().phase
            else {
                panic!("expected displayed partial results");
            };
            assert_eq!(outcome.accepted[0].uid, "first-uid");
            assert_eq!(outcome.remaining[0].uid, "second-uid");
            assert_eq!(outcome.reviewed_blocked[0].pod.uid, "blocked-uid");
        }
    }

    #[test]
    fn missing_apply_result_keeps_original_plan_visible_and_locked() {
        let mut actions = loading_actions();
        let plan = reviewed_plan();
        let revision = actions.revision();
        actions.selection.as_mut().unwrap().phase =
            Phase::Drain(DrainPhase::Applying(plan.clone()));
        assert!(actions.finish_drain_apply(revision, None));
        assert!(actions.drain_scope_locked() && actions.locked());
        assert!(matches!(
            actions.selection.unwrap().phase,
            Phase::Drain(DrainPhase::Unconfirmed(reported)) if reported == plan
        ));
    }

    #[test]
    fn scopes_results_to_the_active_context_and_selection_revision() {
        let mut actions = loading_actions();
        let old_revision = actions.revision();
        assert!(!actions.finish_drain(old_revision, Some("other-context"), Ok(empty_preview())));
        actions.clear();
        assert!(!actions.finish_drain(old_revision, Some("fixture-context"), Ok(empty_preview())));
        actions.selection = loading_actions().selection;
        assert!(!actions.finish_drain(old_revision, Some("fixture-context"), Ok(empty_preview())));
        assert!(actions.finish_drain(
            actions.revision(),
            Some("fixture-context"),
            Ok(empty_preview())
        ));
        assert!(matches!(
            actions.selection.unwrap().phase,
            Phase::Drain(DrainPhase::Ready(preview)) if preview.eligible.is_empty() && preview.blocked.is_empty()
        ));
    }

    #[test]
    fn reports_failures_and_rejects_replacement_nodes_instead_of_showing_empty_results() {
        let mut replacement = empty_preview();
        replacement.node_uid = "replacement".into();
        for result in [Err("Permission denied".into()), Ok(replacement)] {
            let mut actions = loading_actions();
            assert!(actions.finish_drain(actions.revision(), Some("fixture-context"), result));
            assert!(!actions.locked());
            assert!(matches!(
                actions.selection.unwrap().phase,
                Phase::Drain(DrainPhase::Failed(_))
            ));
        }
    }
}
