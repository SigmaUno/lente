use gpui_kit::component::{
    Disableable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    scroll::Scrollbar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    deployment_delete::{
        DeleteReview, DeletionAccepted, DeploymentDeleteError, DeploymentDeleter, PropagationPolicy,
    },
    deployment_restart::{DeploymentRestartError, DeploymentRestarter, RestartReview},
    deployment_scale::{DeploymentScaleError, DeploymentScaler, ScaleReview},
};
use tokio::runtime::Handle;

use super::{DeploymentPanel, DetailState, loading, run_on_tokio, scroll_table};
use crate::browser::read_access::ReadAccess;

pub(super) const TAB: usize = 2;
const UNKNOWN: &str =
    "The outcome could not be confirmed. Refresh the Deployment to check its current state.";

#[derive(Clone, Copy)]
enum Proposal {
    Scale,
    Restart,
    Delete,
}

enum Review {
    Scale {
        scaler: DeploymentScaler,
        review: ScaleReview,
        draft: SharedString,
    },
    Restart {
        restarter: DeploymentRestarter,
        review: RestartReview,
    },
    Delete {
        deleter: DeploymentDeleter,
        review: DeleteReview,
    },
}

enum ApplyOutcome {
    Updated(String),
    DeletionAccepted(DeletionAccepted),
}

enum ApplyError {
    Rejected(String),
    Unconfirmed,
}

impl Review {
    fn target(&self) -> (&str, &str, &str, &str) {
        match self {
            Self::Scale { review, .. } => {
                let before = review.before();
                (
                    &before.namespace,
                    &before.name,
                    &before.uid,
                    &before.resource_version,
                )
            }
            Self::Restart { review, .. } => {
                let change = review.change();
                (
                    &change.namespace,
                    &change.name,
                    &change.uid,
                    &change.base_resource_version,
                )
            }
            Self::Delete { review, .. } => {
                let change = review.change();
                (
                    &change.namespace,
                    &change.name,
                    &change.uid,
                    &change.resource_version,
                )
            }
        }
    }

    fn apply_label(&self) -> &'static str {
        match self {
            Self::Scale { .. } => "Apply scale",
            Self::Restart { .. } => "Apply restart",
            Self::Delete { .. } => "Delete Deployment",
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Scale { review, .. } => format!(
                "Desired replicas · {} → {}",
                review.before().desired_replicas,
                review.previewed().desired_replicas,
            ),
            Self::Restart { review, .. } => {
                let change = review.change();
                let previous = change
                    .previous_restarted_at
                    .as_ref()
                    .map_or_else(|| "unset".into(), |value| format!("{value:?}"));
                format!(
                    "Pod template annotation kubectl.kubernetes.io/restartedAt · {previous} → {}",
                    change.restarted_at,
                )
            }
            Self::Delete { review, .. } => {
                format!(
                    "Delete Deployment · Propagation {}",
                    propagation_description(&review.change().propagation_policy)
                )
            }
        }
    }

    async fn apply(self) -> Result<ApplyOutcome, ApplyError> {
        match self {
            Self::Scale { scaler, review, .. } => scaler
                .apply(review)
                .await
                .map(|snapshot| {
                    ApplyOutcome::Updated(format!(
                        "Desired replicas set to {}. Refresh to see rollout progress.",
                        snapshot.desired_replicas
                    ))
                })
                .map_err(|error| match error {
                    DeploymentScaleError::ApplyUnconfirmed => ApplyError::Unconfirmed,
                    error => ApplyError::Rejected(error.to_string()),
                }),
            Self::Restart { restarter, review } => restarter
                .apply(review)
                .await
                .map(|outcome| {
                    ApplyOutcome::Updated(format!(
                        "Restart requested at {}. Refresh to see rollout progress.",
                        outcome.change.restarted_at
                    ))
                })
                .map_err(|error| match error {
                    DeploymentRestartError::ApplyUnconfirmed => ApplyError::Unconfirmed,
                    error => ApplyError::Rejected(error.to_string()),
                }),
            Self::Delete { deleter, review } => deleter
                .apply(review)
                .await
                .map(ApplyOutcome::DeletionAccepted)
                .map_err(|error| match error {
                    DeploymentDeleteError::ApplyUnconfirmed => ApplyError::Unconfirmed,
                    error => ApplyError::Rejected(error.to_string()),
                }),
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Previewing,
    Reviewing(Box<Review>),
    Applying,
    Applied(ApplyOutcome),
    Failed(String),
    Unconfirmed,
}

impl Phase {
    fn can_preview(&self) -> bool {
        !matches!(
            self,
            Self::Previewing
                | Self::Applying
                | Self::Unconfirmed
                | Self::Applied(ApplyOutcome::DeletionAccepted(_))
        )
    }

    fn from_apply(
        result: Result<Result<ApplyOutcome, ApplyError>, tokio::sync::oneshot::error::RecvError>,
    ) -> Self {
        match result {
            Ok(Ok(outcome)) => Self::Applied(outcome),
            Ok(Err(ApplyError::Rejected(message))) => Self::Failed(message),
            Ok(Err(ApplyError::Unconfirmed)) | Err(_) => Self::Unconfirmed,
        }
    }
}

pub(super) struct DeploymentActions {
    access: ReadAccess,
    runtime: Handle,
    replicas: Entity<InputState>,
    phase: Phase,
    scroll: ScrollHandle,
    review_focus: FocusHandle,
    revision: u64,
    request: Option<Task<()>>,
    _input_subscription: Subscription,
}

impl DeploymentActions {
    pub(super) fn new(
        access: ReadAccess,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<DeploymentPanel>,
    ) -> Self {
        let replicas = cx.new(|cx| InputState::new(window, cx).placeholder("Desired replicas"));
        let input_subscription = cx.subscribe(&replicas, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.actions.clear_preview();
                cx.notify();
            }
        });
        Self {
            access,
            runtime,
            replicas,
            phase: Phase::Idle,
            scroll: ScrollHandle::default(),
            review_focus: cx.focus_handle().tab_stop(true),
            revision: 0,
            request: None,
            _input_subscription: input_subscription,
        }
    }

    pub(super) fn set_replicas(
        &self,
        replicas: i32,
        window: &mut Window,
        cx: &mut Context<DeploymentPanel>,
    ) {
        self.replicas.update(cx, |input, cx| {
            input.set_value(replicas.to_string(), window, cx)
        });
    }

    fn discard(&mut self, phase: Phase) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.phase = phase;
        self.scroll = ScrollHandle::default();
    }

    pub(super) fn clear_preview(&mut self) {
        if matches!(
            self.phase,
            Phase::Previewing | Phase::Reviewing(_) | Phase::Failed(_)
        ) {
            self.discard(Phase::Idle);
        }
    }

    pub(super) fn cancel(&mut self) {
        if matches!(self.phase, Phase::Applying) {
            self.discard(Phase::Unconfirmed);
        } else {
            self.clear_preview();
        }
    }

    pub(super) fn view(&self, cx: &Context<DeploymentPanel>) -> AnyElement {
        let revision = self.revision;
        let can_preview = self.phase.can_preview();
        let locked = !can_preview && !matches!(self.phase, Phase::Previewing);
        let confirm = match &self.phase {
            Phase::Reviewing(review) => Some((
                review.apply_label(),
                matches!(review.as_ref(), Review::Delete { .. }),
            )),
            _ => None,
        };
        let content = match &self.phase {
            Phase::Idle => div().into_any_element(),
            Phase::Previewing => loading("Requesting server dry run…"),
            Phase::Applying => loading("Applying reviewed change…"),
            Phase::Applied(ApplyOutcome::Updated(message)) => Alert::info("deployment-action-applied", message.clone())
                .title("Change applied")
                .into_any_element(),
            Phase::Applied(ApplyOutcome::DeletionAccepted(accepted)) => Alert::info(
                "deployment-delete-accepted",
                format!(
                    "{}/{} may remain in a terminating state while finalizers and dependent resources are processed. Refresh to check its current state.",
                    accepted.change.namespace, accepted.change.name,
                ),
            )
            .title("Deletion accepted")
            .into_any_element(),
            Phase::Failed(message) => Alert::error("deployment-action-failed", message.clone())
                .title("Deployment action failed")
                .into_any_element(),
            Phase::Unconfirmed => Alert::warning("deployment-action-unconfirmed", UNKNOWN)
                .title("Apply unconfirmed")
                .into_any_element(),
            Phase::Reviewing(review) => {
                let (namespace, name, uid, version) = review.target();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().font_semibold().child("Server dry-run review"))
                    .child(format!(
                        "Context {:?} · Namespace {namespace} · Deployment {name}",
                        self.access.context_name()
                    ))
                    .child(review.description())
                    .child(format!("UID {uid} · Resource version {version}"))
                    .into_any_element()
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child("Desired replicas")
                            .child(
                                Input::new(&self.replicas)
                                    .w(px(108.))
                                    .aria_label("Desired replica count")
                                    .disabled(locked),
                            ),
                    )
                    .child(
                        Button::new("preview-deployment-scale")
                            .label("Preview scale")
                            .disabled(!can_preview)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.preview(Proposal::Scale, cx)),
                            ),
                    )
                    .child(
                        Button::new("preview-deployment-restart")
                            .label("Preview restart")
                            .disabled(!can_preview)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.preview(Proposal::Restart, cx)),
                            ),
                    )
                    .child(
                        Button::new("preview-deployment-delete")
                            .label("Preview deletion")
                            .disabled(!can_preview)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.preview(Proposal::Delete, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("deployment-action-review")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .when(confirm.is_some(), |region| {
                                region
                                    .role(Role::Region)
                                    .aria_label("Server dry-run review")
                                    .track_focus(&self.review_focus)
                                    .on_key_down(cx.listener(|this, event, window, cx| {
                                        scroll_table(
                                            &this.actions.scroll,
                                            &this.actions.review_focus,
                                            event,
                                            window,
                                            cx,
                                        );
                                    }))
                            })
                            .child(content),
                    )
                    .child(Scrollbar::vertical(&self.scroll)),
            )
            .when_some(confirm, |view, (apply_label, destructive)| {
                view.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("apply-deployment-action")
                                .label(apply_label)
                                .when(destructive, |button| button.danger())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_review(revision, cx)
                                })),
                        )
                        .child(
                            Button::new("discard-deployment-review")
                                .label("Discard review")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.actions.revision == revision {
                                        this.actions.clear_preview();
                                        cx.notify();
                                    }
                                })),
                        ),
                )
            })
            .into_any_element()
    }
}

impl DeploymentPanel {
    fn preview(&mut self, proposal: Proposal, cx: &mut Context<Self>) {
        if self.tab != TAB || !self.actions.phase.can_preview() {
            return;
        }
        let DetailState::Ready { details, .. } = &self.state else {
            return;
        };
        let name = details.summary.name.clone();
        let uid = details.uid.clone();
        let draft = self.actions.replicas.read(cx).value();
        let access = self.actions.access.clone();
        self.actions.discard(Phase::Previewing);
        let revision = self.actions.revision;
        let response = run_on_tokio(&self.actions.runtime, async move {
            match proposal {
                Proposal::Scale => {
                    let replicas = parse_replicas(&draft)
                        .ok_or("Enter a non-negative whole replica count.")?;
                    let scaler = access.deployment_scaler()?;
                    let read = scaler
                        .read(&name, &uid)
                        .await
                        .map_err(|error| error.to_string())?;
                    if read.snapshot().desired_replicas == replicas {
                        return Err(format!(
                            "The Deployment already requests {replicas} replicas."
                        ));
                    }
                    let review = scaler
                        .preview(&read, replicas)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(Review::Scale {
                        scaler,
                        review,
                        draft,
                    })
                }
                Proposal::Restart => {
                    let restarter = access.deployment_restarter()?;
                    let review = restarter
                        .preview(&name, &uid)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(Review::Restart { restarter, review })
                }
                Proposal::Delete => {
                    let deleter = access.deployment_deleter()?;
                    let review = deleter
                        .preview(&name, &uid, PropagationPolicy::Foreground)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(Review::Delete { deleter, review })
                }
            }
        });
        self.actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.actions.revision != revision {
                    return;
                }
                this.actions.phase = match result {
                    Ok(Ok(review)) => Phase::Reviewing(Box::new(review)),
                    Ok(Err(error)) => Phase::Failed(error),
                    Err(_) => Phase::Failed("The preview request ended unexpectedly.".into()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn apply_review(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != TAB || self.actions.revision != revision {
            return;
        }
        let Phase::Reviewing(review) = &self.actions.phase else {
            return;
        };
        if let Review::Scale { draft, .. } = review.as_ref()
            && draft != &self.actions.replicas.read(cx).value()
        {
            self.actions.clear_preview();
            cx.notify();
            return;
        }
        let Phase::Reviewing(review) = std::mem::replace(&mut self.actions.phase, Phase::Applying)
        else {
            return;
        };
        let response = run_on_tokio(&self.actions.runtime, review.apply());
        self.actions.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.actions.revision == revision {
                    this.actions.phase = Phase::from_apply(result);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

fn propagation_description(policy: &PropagationPolicy) -> &'static str {
    match policy {
        PropagationPolicy::Foreground => {
            "Foreground · Kubernetes marks the Deployment for deletion and waits for blocking dependents to be removed before removing it."
        }
        PropagationPolicy::Background => {
            "Background · Kubernetes removes the Deployment and cleans up its dependents in the background."
        }
        PropagationPolicy::Orphan => {
            "Orphan · Kubernetes leaves the Deployment’s dependents in place."
        }
    }
}

fn parse_replicas(draft: &str) -> Option<i32> {
    draft
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|replicas| *replicas >= 0)
}

#[cfg(test)]
mod tests {
    use lente_kube::deployment_delete::{DeleteChange, DeletionAccepted, PropagationPolicy};

    use super::{ApplyError, ApplyOutcome, Phase, parse_replicas, propagation_description};

    #[test]
    fn accepted_deletion_reports_foreground_effect_and_disables_new_previews() {
        let policy = PropagationPolicy::Foreground;
        let description = propagation_description(&policy);
        assert!(description.starts_with("Foreground"));
        assert!(description.contains("waits for blocking dependents"));
        let accepted = DeletionAccepted {
            change: DeleteChange {
                namespace: "team".into(),
                name: "web".into(),
                uid: "uid-web".into(),
                resource_version: "42".into(),
                propagation_policy: policy,
            },
        };
        let phase = Phase::from_apply(Ok(Ok(ApplyOutcome::DeletionAccepted(accepted))));
        assert!(
            matches!(&phase, Phase::Applied(ApplyOutcome::DeletionAccepted(accepted))
            if accepted.change.uid == "uid-web" && accepted.change.resource_version == "42")
        );
        assert!(!phase.can_preview());
    }

    #[tokio::test]
    async fn replica_input_is_bounded_and_uncertain_apply_requires_a_fresh_selection() {
        assert_eq!(parse_replicas(" 0 "), Some(0));
        assert_eq!(parse_replicas("2147483647"), Some(i32::MAX));
        for invalid in ["", "-1", "1.5", "2147483648"] {
            assert_eq!(parse_replicas(invalid), None);
        }
        assert!(!Phase::from_apply(Ok(Err(ApplyError::Unconfirmed))).can_preview());
        let (sender, response) = tokio::sync::oneshot::channel();
        drop(sender);
        assert!(!Phase::from_apply(response.await).can_preview());
        assert!(Phase::from_apply(Ok(Err(ApplyError::Rejected("Conflict".into())))).can_preview());
    }
}
