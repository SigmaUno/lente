use gpui_kit::component::{
    Disableable, Selectable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::pod_delete::{
    PodDeleteChange, PodDeleteError, PodDeleteReview, PodDeleter, PodDeletionAccepted,
    PodDeletionProgress,
};

use super::{EVICTION_TAB, PodPanel, PodTarget, loading, run_on_tokio};

const DIRECT_DELETE: &str = "Direct Delete bypasses PodDisruptionBudget enforcement. Evict honors applicable disruption budgets.";

pub(in crate::browser) enum PodDeleteEvent {
    Confirm(u64),
    Finished,
}

impl EventEmitter<PodDeleteEvent> for PodPanel {}

struct Identity {
    context: String,
    namespace: String,
    name: String,
    uid: String,
    resource_version: String,
}

impl Identity {
    fn new(context: String, change: &PodDeleteChange) -> Self {
        Self {
            context,
            namespace: change.namespace.clone(),
            name: change.name.clone(),
            uid: change.uid.clone(),
            resource_version: change.resource_version.clone(),
        }
    }

    fn matches(
        &self,
        context: Option<&str>,
        namespace: Option<&str>,
        target: &PodTarget,
        uid: Option<&str>,
    ) -> bool {
        context == Some(self.context.as_str())
            && namespace == Some(self.namespace.as_str())
            && self.name == target.name
            && uid == Some(self.uid.as_str())
    }

    fn render(&self) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(format!("Context {:?}", self.context))
            .child(format!("Namespace {} · Pod {}", self.namespace, self.name))
            .child(format!("UID {}", self.uid))
            .child(format!("Resource version {}", self.resource_version))
    }
}

struct Reviewed {
    deleter: PodDeleter,
    review: PodDeleteReview,
    identity: Identity,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Previewing,
    Reviewing(Box<Reviewed>),
    Applying(Identity),
    Accepted(Identity, PodDeletionProgress),
    Failed(String),
    Unconfirmed(Identity),
}

impl Phase {
    fn from_apply(
        identity: Identity,
        result: Result<
            Result<PodDeletionAccepted, PodDeleteError>,
            tokio::sync::oneshot::error::RecvError,
        >,
    ) -> Self {
        match result {
            Ok(Ok(outcome)) => Self::Accepted(identity, outcome.progress),
            Ok(Err(PodDeleteError::ApplyUnconfirmed)) | Err(_) => Self::Unconfirmed(identity),
            Ok(Err(error)) => Self::Failed(error.to_string()),
        }
    }
}

#[derive(Default)]
pub(super) struct DeleteAction {
    revision: u64,
    phase: Phase,
    request: Option<Task<()>>,
    missing: bool,
}

impl DeleteAction {
    pub(super) fn applying(&self) -> bool {
        matches!(self.phase, Phase::Applying(_))
    }

    fn can_preview(&self, revision: u64) -> bool {
        self.revision == revision
            && !self.missing
            && matches!(self.phase, Phase::Idle | Phase::Failed(_))
    }

    fn reset(&mut self, phase: Phase) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.phase = phase;
    }

    pub(super) fn cancel(&mut self) {
        if !self.applying() {
            self.reset(Phase::Idle);
        }
    }

    pub(super) fn discard_preview(&mut self) {
        if matches!(self.phase, Phase::Previewing | Phase::Reviewing(_)) {
            self.reset(Phase::Idle);
        }
    }

    pub(super) fn set_missing(&mut self, missing: bool) -> bool {
        if self.missing == missing {
            return false;
        }
        self.missing = missing;
        if missing {
            self.discard_preview();
        }
        true
    }

    fn finish(
        &mut self,
        revision: u64,
        result: Result<
            Result<PodDeletionAccepted, PodDeleteError>,
            tokio::sync::oneshot::error::RecvError,
        >,
    ) -> bool {
        if self.revision != revision || !self.applying() {
            return false;
        }
        let Phase::Applying(identity) = std::mem::take(&mut self.phase) else {
            unreachable!()
        };
        self.request = None;
        self.phase = Phase::from_apply(identity, result);
        true
    }
}

impl PodPanel {
    pub(in crate::browser) fn delete_applying(&self) -> bool {
        self.delete.applying()
    }

    pub(super) fn actions_view(&self, cx: &Context<Self>) -> AnyElement {
        let switching_locked = self.delete.applying() || self.eviction.applying();
        let bar = div()
            .flex()
            .gap_2()
            .children([false, true].into_iter().map(|delete| {
                Button::new(if delete {
                    "pod-action-delete"
                } else {
                    "pod-action-evict"
                })
                .label(if delete { "Delete" } else { "Evict" })
                .selected(self.show_delete == delete)
                .disabled(switching_locked)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.delete.applying()
                        || this.eviction.applying()
                        || this.show_delete == delete
                    {
                        return;
                    }
                    this.delete.discard_preview();
                    this.eviction.discard_preview();
                    this.show_delete = delete;
                    cx.notify();
                }))
            }));
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(bar)
            .child(div().flex_1().min_h_0().child(if self.show_delete {
                self.delete_view(cx)
            } else {
                self.eviction_view(cx)
            }))
            .into_any_element()
    }

    fn delete_view(&self, cx: &Context<Self>) -> AnyElement {
        let revision = self.delete.revision;
        let content = match &self.delete.phase {
            Phase::Idle => div().into_any_element(),
            Phase::Previewing => loading("Reading Pod and requesting server dry run…"),
            Phase::Reviewing(reviewed) => {
                let change = reviewed.review.change();
                div().flex().flex_col().gap_2()
                    .child(div().font_semibold().child("Server dry-run review"))
                    .child(reviewed.identity.render())
                    .child(review_grace(change.configured_grace_period_seconds))
                    .child(format!("Finalizers reported · {}. Kubernetes handles finalizer completion.", change.finalizers))
                    .child(format!("Dry-run result · {}", progress_label(reviewed.review.previewed())))
                    .child(div().flex().gap_2()
                        .child(Button::new("confirm-pod-delete").label("Delete Pod").danger()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.delete.revision == revision && matches!(this.delete.phase, Phase::Reviewing(_)) {
                                    cx.emit(PodDeleteEvent::Confirm(revision));
                                }
                            })))
                        .child(Button::new("discard-pod-delete").label("Discard review")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.delete.revision == revision {
                                    this.delete.discard_preview();
                                    cx.notify();
                                }
                            }))))
                    .into_any_element()
            }
            Phase::Applying(identity) => identity.render()
                .child(loading("Submitting reviewed Pod deletion…"))
                .into_any_element(),
            Phase::Accepted(identity, progress) => identity.render()
                .child(Alert::info("pod-delete-accepted", format!(
                    "{} Refresh the Pod list to check whether the original UID is still present.",
                    progress_label(*progress)
                )).title("Pod deletion accepted"))
                .into_any_element(),
            Phase::Failed(error) => Alert::error("pod-delete-failed", error.clone())
                .title("Pod deletion failed").into_any_element(),
            Phase::Unconfirmed(identity) => identity.render()
                .child(Alert::warning(
                    "pod-delete-unconfirmed",
                    "The request may have been accepted. Refresh the Pod list and reopen the verified Pod before starting a new review.",
                ).title("Pod deletion outcome unconfirmed"))
                .into_any_element(),
        };
        div()
            .id("pod-delete-actions")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(DIRECT_DELETE)
            .when(self.delete.missing, |view| {
                view.child("The selected Pod is missing from the current snapshot.")
            })
            .when(
                !self.delete.missing && self.verified_action_uid().is_none(),
                |view| view.child("Select a Pod with a verified UID to preview deletion."),
            )
            .when(
                matches!(self.delete.phase, Phase::Idle | Phase::Failed(_)),
                |view| {
                    view.child(
                        Button::new("preview-pod-delete")
                            .label("Preview deletion")
                            .disabled(
                                !self.delete.can_preview(revision)
                                    || self.verified_action_uid().is_none()
                                    || self.eviction.applying(),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.preview_delete(revision, cx)
                                }),
                            ),
                    )
                },
            )
            .child(content)
            .into_any_element()
    }

    fn preview_delete(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != EVICTION_TAB
            || !self.show_delete
            || !self.delete.can_preview(revision)
            || self.eviction.applying()
        {
            return;
        }
        let Some(uid) = self.verified_action_uid().map(str::to_owned) else {
            return;
        };
        let access = self.access.clone();
        let name = self.target.name.clone();
        self.delete.reset(Phase::Previewing);
        let revision = self.delete.revision;
        let response = run_on_tokio(&self.runtime, async move {
            let context = access.context_name().to_owned();
            let namespace = access.namespace_name().to_owned();
            let deleter = access.pod_deleter()?;
            let review = deleter
                .preview(&namespace, &name, &uid)
                .await
                .map_err(|error| error.to_string())?;
            let identity = Identity::new(context, review.change());
            Ok::<_, String>(Reviewed {
                deleter,
                review,
                identity,
            })
        });
        self.delete.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The preview request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.delete.revision == revision
                    && matches!(this.delete.phase, Phase::Previewing)
                {
                    this.delete.request = None;
                    this.delete.phase = result.map_or_else(Phase::Failed, |reviewed| {
                        Phase::Reviewing(Box::new(reviewed))
                    });
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(in crate::browser) fn confirm_delete(
        &mut self,
        revision: u64,
        context: Option<&str>,
        namespace: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.tab != EVICTION_TAB
            || !self.show_delete
            || self.delete.revision != revision
            || self.delete.missing
            || self.eviction.applying()
        {
            return;
        }
        let Phase::Reviewing(reviewed) = &self.delete.phase else {
            return;
        };
        if !reviewed
            .identity
            .matches(context, namespace, &self.target, self.verified_action_uid())
        {
            return;
        }
        let Phase::Reviewing(reviewed) = std::mem::take(&mut self.delete.phase) else {
            unreachable!()
        };
        let Reviewed {
            deleter,
            review,
            identity,
        } = *reviewed;
        self.delete.phase = Phase::Applying(identity);
        let response = run_on_tokio(&self.runtime, async move { deleter.apply(review).await });
        self.delete.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.delete.finish(revision, result) {
                    cx.emit(PodDeleteEvent::Finished);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

fn review_grace(configured: Option<u64>) -> String {
    configured.map_or_else(
        || "Grace period · Kubernetes server default".into(),
        |seconds| format!("Grace period · server default for this Pod ({seconds} s configured)"),
    )
}

fn progress_label(progress: PodDeletionProgress) -> String {
    match progress {
        PodDeletionProgress::Accepted => "The API reported acceptance.".into(),
        PodDeletionProgress::Terminating {
            grace_period_seconds,
            finalizers,
        } => {
            let grace = grace_period_seconds
                .map_or_else(|| "unreported".into(), |seconds| format!("{seconds} s"));
            format!("The API reported termination · grace {grace} · {finalizers} finalizers.")
        }
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::pod_delete::{
        PodDeleteChange, PodDeleteError, PodDeletionAccepted, PodDeletionProgress,
    };

    use super::{
        DIRECT_DELETE, DeleteAction, Identity, Phase, PodTarget, progress_label, review_grace,
    };

    fn change() -> PodDeleteChange {
        PodDeleteChange {
            namespace: "team".into(),
            name: "web".into(),
            uid: "selected-uid".into(),
            resource_version: "17".into(),
            configured_grace_period_seconds: Some(45),
            finalizers: 2,
        }
    }

    #[test]
    fn confirmation_requires_current_context_namespace_and_verified_uid() {
        let change = change();
        let identity = Identity::new("fixture".into(), &change);
        assert_eq!(identity.resource_version, "17");
        let target = PodTarget {
            name: "web".into(),
            expected_uid: Some("selected-uid".into()),
        };
        let uid = target.verified_action_uid("selected-uid");
        assert!(identity.matches(Some("fixture"), Some("team"), &target, uid));
        assert!(!identity.matches(Some("other"), Some("team"), &target, uid));
        assert!(!identity.matches(Some("fixture"), Some("other"), &target, uid));
        assert!(!identity.matches(
            Some("fixture"),
            Some("team"),
            &target,
            target.verified_action_uid("replacement")
        ));
        assert!(!identity.matches(
            Some("fixture"),
            Some("team"),
            &PodTarget {
                name: "other".into(),
                ..target.clone()
            },
            uid
        ));
        let unverified = PodTarget {
            expected_uid: None,
            ..target
        };
        assert!(!identity.matches(
            Some("fixture"),
            Some("team"),
            &unverified,
            unverified.verified_action_uid("selected-uid")
        ));
    }

    #[tokio::test]
    async fn disappearing_pod_discards_preview_but_apply_keeps_uncertainty_until_deliberately_dismissed()
     {
        let mut action = DeleteAction::default();
        action.reset(Phase::Previewing);
        let preview = action.revision;
        assert!(action.set_missing(true));
        assert!(matches!(action.phase, Phase::Idle));
        assert!(!action.can_preview(action.revision));
        action.set_missing(false);
        assert!(!action.can_preview(preview));

        let (reply, response) = tokio::sync::oneshot::channel();
        drop(reply);
        for result in [Ok(Err(PodDeleteError::ApplyUnconfirmed)), response.await] {
            action.set_missing(false);
            action.reset(Phase::Applying(Identity::new("fixture".into(), &change())));
            let applying = action.revision;
            action.cancel();
            action.set_missing(true);
            assert!(action.applying());
            assert!(!action.finish(preview, Ok(Err(PodDeleteError::Conflict))));
            assert!(action.finish(applying, result));
            action.discard_preview();
            assert!(!action.applying());
            assert!(
                matches!(&action.phase, Phase::Unconfirmed(identity) if identity.uid == "selected-uid" && identity.resource_version == "17")
            );
            assert!(!action.can_preview(action.revision));
        }
    }

    #[test]
    fn accepted_termination_is_visible_without_offering_a_second_delete() {
        let mut action = DeleteAction::default();
        action.reset(Phase::Applying(Identity::new("fixture".into(), &change())));
        let progress = PodDeletionProgress::Terminating {
            grace_period_seconds: Some(44),
            finalizers: 2,
        };
        assert!(action.finish(
            action.revision,
            Ok(Ok(PodDeletionAccepted {
                change: change(),
                progress
            }))
        ));
        assert!(matches!(action.phase, Phase::Accepted(_, outcome) if outcome == progress));
        assert!(!action.can_preview(action.revision));
        assert_eq!(
            progress_label(progress),
            "The API reported termination · grace 44 s · 2 finalizers."
        );
        assert_eq!(
            progress_label(PodDeletionProgress::Accepted),
            "The API reported acceptance."
        );
        assert_eq!(
            review_grace(Some(45)),
            "Grace period · server default for this Pod (45 s configured)"
        );
        assert_eq!(
            review_grace(None),
            "Grace period · Kubernetes server default"
        );
        assert!(DIRECT_DELETE.contains("bypasses PodDisruptionBudget enforcement"));
    }
}
