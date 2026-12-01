use gpui_kit::component::{Disableable, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    ollama::{OllamaError, PodEvidenceSnapshot},
    pods::PodSummary,
    resources::valid_resource_uid,
};

use super::{Details, PodPanel};

mod generation;

use generation::{Generation, Review};

#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Unverified,
    Present(String),
}

impl Observation {
    fn permits(&self, verified_uid: &str) -> bool {
        match self {
            Self::Unverified => false,
            Self::Present(uid) => uid == verified_uid,
        }
    }
}

#[derive(Default)]
pub(super) struct EvidencePreview {
    review: Option<Result<Review, OllamaError>>,
    generation: Generation,
    observed: Option<Observation>,
}

impl EvidencePreview {
    pub(super) fn is_open(&self) -> bool {
        self.review.is_some()
    }

    pub(super) fn close(&mut self) {
        self.generation.reset();
        self.review = None;
    }

    pub(super) fn permits(&self, uid: &str) -> bool {
        valid_resource_uid(uid) && self.observed.as_ref().is_none_or(|pod| pod.permits(uid))
    }
}

impl PodPanel {
    pub(super) fn observe_evidence_pod(&mut self, pods: &[PodSummary]) -> bool {
        let observed = pods
            .iter()
            .find(|pod| {
                pod.name == self.target.name && pod.namespace == self.access.namespace_name()
            })
            .and_then(|pod| pod.uid.as_deref())
            .filter(|uid| valid_resource_uid(uid))
            .map_or(Observation::Unverified, |uid| {
                Observation::Present(uid.into())
            });
        if self.evidence.observed.as_ref() == Some(&observed) {
            return false;
        }
        if let Details::Ready { uid, .. } = &self.details
            && !observed.permits(uid)
        {
            self.evidence.close();
            self.logs.selected.clear();
        }
        self.evidence.observed = Some(observed);
        true
    }

    pub(super) fn explain_button(&self, cx: &Context<Self>) -> Button {
        Button::new("explain-pod-evidence")
            .label("Explain this pod")
            .accessibility_label("Explain this pod, review local evidence")
            .disabled(
                !matches!(&self.details, Details::Ready { uid, .. } if self.evidence.permits(uid)),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_evidence(window, cx)))
    }

    pub(super) fn open_evidence(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Details::Ready { uid, .. } = &self.details else {
            return;
        };
        if self.tab != 0 || self.evidence.is_open() || !self.evidence.permits(uid) {
            return;
        }
        self.evidence.review = Some(
            self.evidence_snapshot()
                .map(|snapshot| Review::new(snapshot, window, cx)),
        );
        cx.notify();
    }

    fn evidence_snapshot(&self) -> Result<PodEvidenceSnapshot, OllamaError> {
        let Details::Ready { uid, evidence, .. } = &self.details else {
            return Err(OllamaError::InvalidEvidence);
        };
        if !self.evidence.permits(uid) {
            return Err(OllamaError::InvalidEvidence);
        }
        PodEvidenceSnapshot::with_log_excerpts(
            self.access.namespace_name(),
            &self.target.name,
            uid,
            evidence,
            &self.logs.excerpts(self.previous && self.multiple.is_none()),
        )
    }

    fn remove_log_excerpt(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != 0 || !self.evidence.is_open() || !self.logs.selected.contains(&id) {
            return;
        }
        self.logs.select(id, false);
        self.evidence.generation.reset();
        let snapshot = self.evidence_snapshot();
        match (&mut self.evidence.review, snapshot) {
            (Some(Ok(review)), Ok(snapshot)) => review.replace_snapshot(snapshot, window, cx),
            (_, snapshot) => {
                self.evidence.review =
                    Some(snapshot.map(|snapshot| Review::new(snapshot, window, cx)))
            }
        }
        cx.notify();
    }

    pub(super) fn evidence_view(&self, cx: &Context<Self>) -> AnyElement {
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
                    .justify_between()
                    .gap_2()
                    .child("Review Pod evidence")
                    .child(
                        Button::new("close-pod-evidence")
                            .label("Back to status")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.evidence.close();
                                cx.notify();
                            })),
                    ),
            )
            .child(format!("Context · {}", self.access.context_name()))
            .when(!self.logs.selected.is_empty(), |view| {
                view.child(div().flex().flex_wrap().gap_2().children(
                    self.logs.selected.iter().map(|id| {
                        let id = *id;
                        Button::new(("remove-log-excerpt", id))
                            .label(format!("Remove log-{id}"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_log_excerpt(id, window, cx)
                            }))
                    }),
                ))
            })
            .when_some(self.evidence.review.as_ref(), |view, review| {
                view.child(match review {
                    Ok(review) => review.render(&self.evidence.generation, cx),
                    Err(error) => Alert::error("pod-evidence-unavailable", error.to_string())
                        .title("Pod evidence preview unavailable")
                        .into_any_element(),
                })
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{EvidencePreview, Observation};

    #[test]
    fn evidence_remains_bound_to_the_verified_pod() {
        let mut preview = EvidencePreview::default();
        assert!(preview.permits("pod-current"));
        assert!(!preview.permits("invalid\nuid"));
        preview.observed = Some(Observation::Present("pod-replacement".into()));
        assert!(!preview.permits("pod-current"));
        preview.observed = Some(Observation::Unverified);
        assert!(!preview.permits("pod-current"));
        preview.observed = Some(Observation::Present("pod-current".into()));
        assert!(preview.permits("pod-current"));
    }
}
