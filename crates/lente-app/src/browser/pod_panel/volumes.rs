use gpui_kit::component::{
    Disableable,
    alert::Alert,
    button::Button,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    pvc_usage::{BoundPvc, PodPvcSelection, PvcUsage},
    resources::valid_resource_uid,
};

use super::{Details, PodPanel, PodTarget, loading, run_on_tokio};

pub(super) const VOLUMES_TAB: usize = 5;

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Verifying,
    Loading,
    Ready(Box<PvcUsage>),
    Failed(&'static str, String),
}

#[derive(Default)]
struct Query {
    claim: Option<BoundPvc>,
    phase: Phase,
    revision: u64,
    missing: bool,
}

impl Query {
    fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.phase = Phase::Idle;
    }

    fn claim(&self, revision: u64) -> Option<&BoundPvc> {
        if self.revision != revision
            || self.missing
            || matches!(self.phase, Phase::Verifying | Phase::Loading)
        {
            return None;
        }
        self.claim.as_ref()
    }

    fn complete(&mut self, revision: u64, result: Result<PvcUsage, String>) -> bool {
        if self.revision != revision || !matches!(self.phase, Phase::Loading) {
            return false;
        }
        self.phase = match result {
            Ok(usage) => Phase::Ready(Box::new(usage)),
            Err(error) => Phase::Failed("Could not load volume usage", error),
        };
        true
    }
}

pub(super) struct VolumeUsageView {
    claims: Vec<String>,
    picker: Entity<SelectState<SearchableVec<String>>>,
    query: Query,
    request: Option<Task<()>>,
    _selection: Subscription,
}

impl VolumeUsageView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<PodPanel>) -> Self {
        let picker = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let selection = cx.subscribe(&picker, |this, _, SelectEvent::Confirm(claim), cx| {
            if this.tab == VOLUMES_TAB {
                this.verify_volume_claim(claim.as_deref(), cx);
            }
        });
        Self {
            claims: Vec::new(),
            picker,
            query: Query::default(),
            request: None,
            _selection: selection,
        }
    }

    pub(super) fn set_claims(
        &mut self,
        claims: Vec<String>,
        window: &mut Window,
        cx: &mut Context<PodPanel>,
    ) {
        self.cancel();
        self.query.claim = None;
        self.picker.update(cx, |picker, cx| {
            picker.set_items(SearchableVec::from(claims.clone()), window, cx);
            picker.set_selected_index(None, window, cx);
        });
        self.claims = claims;
    }

    pub(super) fn cancel(&mut self) {
        self.request = None;
        self.query.clear();
    }

    pub(super) fn set_missing(&mut self, missing: bool) -> bool {
        if self.query.missing == missing {
            return false;
        }
        self.query.missing = missing;
        if missing {
            self.cancel();
            self.query.claim = None;
        }
        true
    }
}

impl PodTarget {
    fn volume_uid(&self, details_uid: &str) -> Option<&str> {
        self.expected_uid
            .as_deref()
            .filter(|uid| *uid == details_uid && valid_resource_uid(uid))
    }

    fn usage_selection(
        &self,
        namespace: &str,
        details_uid: &str,
        claim: &BoundPvc,
    ) -> Option<PodPvcSelection> {
        if claim.namespace != namespace || !valid_resource_uid(&claim.uid) {
            return None;
        }
        let uid = self.volume_uid(details_uid)?;
        Some(PodPvcSelection {
            namespace: namespace.into(),
            pod: self.name.clone(),
            pod_uid: uid.into(),
            claim: claim.name.clone(),
            claim_uid: claim.uid.clone(),
        })
    }
}

impl PodPanel {
    fn volume_pod_uid(&self) -> Option<&str> {
        if self.volumes.query.missing {
            return None;
        }
        let Details::Ready { uid, .. } = &self.details else {
            return None;
        };
        self.target.volume_uid(uid)
    }

    fn verify_volume_claim(&mut self, claim: Option<&str>, cx: &mut Context<Self>) {
        self.volumes.cancel();
        self.volumes.query.claim = None;
        let (Some(claim), Some(_)) = (claim, self.volume_pod_uid()) else {
            cx.notify();
            return;
        };
        if !self.volumes.claims.iter().any(|name| name == claim) {
            cx.notify();
            return;
        }
        let claim = claim.to_owned();
        let access = self.access.clone();
        self.volumes.query.phase = Phase::Verifying;
        let revision = self.volumes.query.revision;
        let response = run_on_tokio(&self.runtime, async move {
            let namespace = access.namespace_name().to_owned();
            let verified = access.verify_bound_pvc(&claim).await?;
            if verified.namespace != namespace
                || verified.name != claim
                || !valid_resource_uid(&verified.uid)
            {
                return Err(
                    "The verified claim did not match the selected name and namespace.".into(),
                );
            }
            Ok(verified)
        });
        self.volumes.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await.unwrap_or_else(|_| {
                Err("The claim verification request ended unexpectedly.".into())
            });
            let _ = this.update(cx, |this, cx| {
                let query = &mut this.volumes.query;
                if query.revision == revision {
                    query.phase = match result {
                        Ok(claim) => {
                            query.claim = Some(claim);
                            Phase::Idle
                        }
                        Err(error) => Phase::Failed("Could not verify a bound PVC", error),
                    };
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn load_volume_usage(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != VOLUMES_TAB {
            return;
        }
        let (Some(claim), Some(uid)) = (self.volumes.query.claim(revision), self.volume_pod_uid())
        else {
            return;
        };
        if !self.volumes.claims.contains(&claim.name) {
            return;
        }
        let Some(target) = self
            .target
            .usage_selection(self.access.namespace_name(), uid, claim)
        else {
            return;
        };
        let access = self.access.clone();
        self.volumes.cancel();
        self.volumes.query.phase = Phase::Loading;
        let revision = self.volumes.query.revision;
        let response = run_on_tokio(&self.runtime, async move {
            let usage = access.pod_pvc_usage(&target).await?;
            if usage.selection != target {
                return Err("The returned usage did not match the selected Pod and PVC.".into());
            }
            Ok(usage)
        });
        self.volumes.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The volume usage request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.volumes.query.complete(revision, result) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn volume_usage_view(&self, cx: &Context<Self>) -> AnyElement {
        let view = &self.volumes;
        if self.volume_pod_uid().is_none() {
            return Alert::info(
                "volume-pod-unavailable",
                "Select a current Pod with a verified UID to load volume usage.",
            )
            .into_any_element();
        }
        if view.claims.is_empty() {
            return Alert::info(
                "volume-no-claims",
                "This Pod has no directly declared PVC with a unique volume reference.",
            )
            .into_any_element();
        }
        let revision = view.query.revision;
        let content = match &view.query.phase {
            Phase::Idle if view.query.claim.is_none() => div()
                .child("Choose a directly declared PVC to verify that it is bound.")
                .into_any_element(),
            Phase::Idle => div().into_any_element(),
            Phase::Verifying => loading("Verifying the selected PVC…"),
            Phase::Loading => loading("Reading volume usage from the scheduled Node…"),
            Phase::Ready(usage) => render_usage(usage),
            Phase::Failed(title, error) => Alert::error("volume-usage-error", error.clone())
                .title(*title)
                .into_any_element(),
        };
        div()
            .id("pod-volume-usage")
            .size_full()
            .overflow_scroll()
            .child(
                div()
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
                                Select::new(&view.picker)
                                    .w(px(260.))
                                    .placeholder("Choose a PVC")
                                    .accessibility_label(
                                        "Persistent volume claim declared by the selected Pod",
                                    ),
                            )
                            .child(
                                Button::new("load-pod-volume-usage")
                                    .label("Load usage")
                                    .disabled(view.query.claim(revision).is_none())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.load_volume_usage(revision, cx)
                                    })),
                            ),
                    )
                    .when_some(view.query.claim.as_ref(), |pane, claim| {
                        pane.child(format!(
                            "PVC {}/{} · UID {}",
                            claim.namespace, claim.name, claim.uid
                        ))
                    })
                    .child(content),
            )
            .into_any_element()
    }
}

fn render_usage(usage: &PvcUsage) -> AnyElement {
    let body = div().flex().flex_col().gap_2().child(format!(
        "Source Node {} · Pod volume {}",
        usage.node, usage.volume
    ));
    let Some(sample) = &usage.sample else {
        return body
            .child(Alert::info(
                "volume-usage-unavailable",
                "The kubelet did not report a usage sample for this volume.",
            ))
            .into_any_element();
    };
    body.child(format!("Sample time · {}", sample.observed_at))
        .children(
            [
                ("Used bytes", sample.used_bytes),
                ("Capacity bytes", sample.capacity_bytes),
                ("Available bytes", sample.available_bytes),
                ("Inodes", sample.inodes),
                ("Inodes used", sample.inodes_used),
                ("Inodes free", sample.inodes_free),
            ]
            .map(|(label, value)| div().child(format!("{label} · {}", value_label(value)))),
        )
        .into_any_element()
}

fn value_label(value: Option<u64>) -> String {
    value.map_or_else(|| "Unreported".into(), |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use lente_kube::pvc_usage::BoundPvc;

    use super::{Phase, PodTarget, Query, value_label};

    fn claim() -> BoundPvc {
        BoundPvc {
            namespace: "team".into(),
            name: "files".into(),
            uid: "claim-uid".into(),
        }
    }

    #[test]
    fn usage_selection_requires_matching_pod_uid_and_claim_namespace() {
        let pod = PodTarget {
            name: "web".into(),
            expected_uid: Some("pod-uid".into()),
        };
        let claim = claim();
        let selection = pod.usage_selection("team", "pod-uid", &claim).unwrap();
        assert_eq!(
            (selection.pod_uid.as_str(), selection.claim_uid.as_str()),
            ("pod-uid", "claim-uid")
        );
        assert!(pod.usage_selection("team", "replacement", &claim).is_none());
        assert!(pod.usage_selection("other", "pod-uid", &claim).is_none());
    }

    #[test]
    fn load_requires_verified_claim_and_rejects_stale_results() {
        let mut query = Query::default();
        assert!(query.claim(query.revision).is_none());
        query.claim = Some(claim());
        let old = query.revision;
        assert!(query.claim(old).is_some());
        query.phase = Phase::Loading;
        assert!(query.claim(old).is_none());
        query.clear();
        query.phase = Phase::Loading;
        assert!(!query.complete(old, Err("stale fixture".into())));
        assert!(query.complete(query.revision, Err("current fixture".into())));
        query.missing = true;
        assert!(query.claim(query.revision).is_none());
        assert_eq!(value_label(None), "Unreported");
        assert_eq!(value_label(Some(0)), "0");
    }
}
