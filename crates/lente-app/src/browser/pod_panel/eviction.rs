use gpui_kit::component::{
    Disableable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::pod_eviction::{EvictionReview, EvictionTarget, PodEvictionError, PodEvictor};

use super::{PodPanel, PodTarget, loading, run_on_tokio};

pub(super) const EVICTION_TAB: usize = 3;

struct Failure {
    title: &'static str,
    message: String,
}

impl From<PodEvictionError> for Failure {
    fn from(error: PodEvictionError) -> Self {
        let title = match error {
            PodEvictionError::DisruptionBudget => "PodDisruptionBudget blocked eviction",
            PodEvictionError::GetForbidden | PodEvictionError::EvictionForbidden => {
                "Eviction permission denied"
            }
            PodEvictionError::Conflict | PodEvictionError::NotFound => "Pod changed or disappeared",
            PodEvictionError::ProtectedPod | PodEvictionError::Terminating => {
                "Pod is ineligible for eviction"
            }
            _ => "Pod eviction failed",
        };
        Self {
            title,
            message: error.to_string(),
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Previewing,
    Reviewing(Box<Reviewed>),
    Applying,
    Accepted,
    Failed(Failure),
    Unconfirmed,
}

struct Reviewed {
    evictor: PodEvictor,
    review: EvictionReview,
}

impl Phase {
    fn from_apply(
        result: Result<
            Result<EvictionTarget, PodEvictionError>,
            tokio::sync::oneshot::error::RecvError,
        >,
    ) -> Self {
        match result {
            Ok(Ok(_)) => Self::Accepted,
            Ok(Err(PodEvictionError::ApplyUnconfirmed)) | Err(_) => Self::Unconfirmed,
            Ok(Err(error)) => Self::Failed(error.into()),
        }
    }
}

#[derive(Default)]
pub(super) struct EvictionAction {
    phase: Phase,
    revision: u64,
    request: Option<Task<()>>,
    missing: bool,
}

impl EvictionAction {
    fn can_preview(&self, revision: u64) -> bool {
        self.revision == revision
            && !self.missing
            && matches!(self.phase, Phase::Idle | Phase::Failed(_))
    }

    fn reset(&mut self, phase: Phase) {
        self.revision = self.revision.wrapping_add(1);
        self.phase = phase;
        self.request = None;
    }

    pub(super) fn applying(&self) -> bool {
        matches!(self.phase, Phase::Applying)
    }

    pub(super) fn cancel(&mut self) {
        self.reset(Phase::Idle);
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
}

impl PodTarget {
    fn matches_eviction(
        &self,
        namespace: &str,
        uid: Option<&str>,
        target: &EvictionTarget,
    ) -> bool {
        self.name == target.name && namespace == target.namespace && uid == Some(&target.uid)
    }
}

impl PodPanel {
    pub(super) fn eviction_view(&self, cx: &Context<Self>) -> AnyElement {
        let action = &self.eviction;
        let revision = action.revision;
        let content = match &action.phase {
            Phase::Idle => div().into_any_element(),
            Phase::Previewing => loading("Reading Pod and requesting server dry run…"),
            Phase::Reviewing(reviewed) => {
                let target = reviewed.review.target();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().font_semibold().child("Server dry-run review"))
                    .child(format!("Context {:?}", self.access.context_name()))
                    .child(format!("Namespace {} · Pod {}", target.namespace, target.name))
                    .child(format!("UID {}", target.uid))
                    .child(format!("Resource version {}", target.resource_version))
                    .child("Eviction can interrupt the workload. Kubernetes checks disruption budgets again on apply.")
                    .child(
                        div().flex().flex_wrap().gap_2()
                            .child(
                                Button::new("apply-pod-eviction")
                                    .label("Apply eviction")
                                    .danger()
                                    .on_click(cx.listener(move |this, _, _, cx| this.apply_eviction(revision, cx))),
                            )
                            .child(
                                Button::new("discard-pod-eviction")
                                    .label("Discard review")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.eviction.revision == revision {
                                            this.eviction.discard_preview();
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            Phase::Applying => loading("Submitting reviewed Pod eviction…"),
            Phase::Accepted => Alert::info(
                "pod-eviction-accepted",
                "Kubernetes accepted the eviction. The Pod may still be terminating.",
            ).title("Eviction accepted").into_any_element(),
            Phase::Failed(failure) => Alert::error("pod-eviction-failed", failure.message.clone())
                .title(failure.title)
                .into_any_element(),
            Phase::Unconfirmed => Alert::warning(
                "pod-eviction-unconfirmed",
                "The eviction may have been accepted. Close and reopen Pod details from a refreshed list before trying again.",
            ).title("Eviction outcome unconfirmed").into_any_element(),
        };
        div()
            .id("pod-eviction-actions")
            .flex_1()
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(action.missing, |view| {
                        view.child("The selected Pod is missing from the current snapshot.")
                    })
                    .when(
                        !action.missing && self.verified_action_uid().is_none(),
                        |view| view.child("Select a Pod with a verified UID to preview eviction."),
                    )
                    .when(
                        matches!(action.phase, Phase::Idle | Phase::Failed(_)),
                        |view| {
                            view.child(
                                Button::new("preview-pod-eviction")
                                    .label("Preview eviction")
                                    .disabled(
                                        !action.can_preview(revision)
                                            || self.verified_action_uid().is_none(),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.preview_eviction(revision, cx)
                                    })),
                            )
                        },
                    )
                    .child(content),
            )
            .into_any_element()
    }

    fn preview_eviction(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != EVICTION_TAB || !self.eviction.can_preview(revision) {
            return;
        }
        let Some(uid) = self.verified_action_uid().map(str::to_owned) else {
            return;
        };
        let name = self.target.name.clone();
        let access = self.access.clone();
        self.eviction.reset(Phase::Previewing);
        let revision = self.eviction.revision;
        let response = run_on_tokio(&self.runtime, async move {
            let namespace = access.namespace_name().to_owned();
            let evictor = access.pod_evictor().map_err(|message| Failure {
                title: "Could not prepare eviction",
                message,
            })?;
            let review = evictor.preview(&namespace, &name, &uid).await?;
            Ok(Reviewed { evictor, review })
        });
        self.eviction.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.eviction.revision == revision {
                    this.eviction.phase = match result {
                        Ok(Ok(review)) => Phase::Reviewing(Box::new(review)),
                        Ok(Err(failure)) => Phase::Failed(failure),
                        Err(_) => Phase::Failed(Failure {
                            title: "Could not preview eviction",
                            message: "The preview request ended unexpectedly.".into(),
                        }),
                    };
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn apply_eviction(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != EVICTION_TAB || self.eviction.revision != revision || self.eviction.missing {
            return;
        }
        let Phase::Reviewing(reviewed) = &self.eviction.phase else {
            return;
        };
        if !self.target.matches_eviction(
            self.access.namespace_name(),
            self.verified_action_uid(),
            reviewed.review.target(),
        ) {
            return;
        }
        let Phase::Reviewing(reviewed) =
            std::mem::replace(&mut self.eviction.phase, Phase::Applying)
        else {
            return;
        };
        let Reviewed { evictor, review } = *reviewed;
        let response = run_on_tokio(&self.runtime, async move { evictor.apply(review).await });
        self.eviction.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.eviction.revision == revision {
                    this.eviction.phase = Phase::from_apply(result);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use lente_kube::pod_eviction::{EvictionTarget, PodEvictionError};

    use super::{EvictionAction, Failure, Phase, PodTarget};

    #[test]
    fn eviction_requires_the_selected_uid_and_an_exact_review_target() {
        let selection = PodTarget {
            name: "web".into(),
            expected_uid: Some("selected-uid".into()),
        };
        assert_eq!(selection.verified_action_uid("replacement"), None);
        let uid = selection.verified_action_uid("selected-uid");
        let mut target = EvictionTarget {
            namespace: "team".into(),
            name: "web".into(),
            uid: "selected-uid".into(),
            resource_version: "17".into(),
        };
        assert!(selection.matches_eviction("team", uid, &target));
        assert!(!selection.matches_eviction("other", uid, &target));
        target.name = "different".into();
        assert!(!selection.matches_eviction("team", uid, &target));
        let unpinned = PodTarget {
            expected_uid: None,
            ..selection
        };
        assert_eq!(unpinned.verified_action_uid("selected-uid"), None);
    }

    #[tokio::test]
    async fn stale_selection_discards_preview_and_uncertain_apply_stays_locked() {
        let mut action = EvictionAction::default();
        action.reset(Phase::Previewing);
        let revision = action.revision;
        assert!(action.set_missing(true));
        assert!(matches!(action.phase, Phase::Idle));
        assert!(!action.can_preview(action.revision));
        action.set_missing(false);
        assert!(!action.can_preview(revision));
        assert!(action.can_preview(action.revision));

        let (reply, response) = tokio::sync::oneshot::channel();
        drop(reply);
        for result in [Ok(Err(PodEvictionError::ApplyUnconfirmed)), response.await] {
            action.reset(Phase::from_apply(result));
            action.discard_preview();
            assert!(matches!(action.phase, Phase::Unconfirmed));
            assert!(!action.can_preview(action.revision));
        }
    }

    #[test]
    fn budget_rbac_and_conflict_have_distinct_user_visible_outcomes() {
        for (error, title) in [
            (
                PodEvictionError::DisruptionBudget,
                "PodDisruptionBudget blocked eviction",
            ),
            (
                PodEvictionError::EvictionForbidden,
                "Eviction permission denied",
            ),
            (PodEvictionError::Conflict, "Pod changed or disappeared"),
        ] {
            assert_eq!(Failure::from(error).title, title);
        }
    }
}
