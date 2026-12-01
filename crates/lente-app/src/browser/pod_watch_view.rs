use std::{future::Future, sync::Arc};

use gpui_kit::*;
use lente_kube::{
    pod_watch::{PodWatchError, PodWatchState, PodWatchStatus},
    pods::PodSummary,
};
use tokio::sync::watch;

use super::{Browser, BrowserView, Resources, run_on_tokio};

enum Status {
    Watching(PodWatchStatus),
    Stopped,
}

pub(super) struct PodWatchView {
    initial: Arc<[PodSummary]>,
    snapshot: Option<Arc<[PodSummary]>>,
    status: Status,
}

impl PodWatchView {
    fn new(initial: Arc<[PodSummary]>, snapshot: Option<Arc<[PodSummary]>>) -> Self {
        Self {
            initial,
            snapshot,
            status: Status::Watching(PodWatchStatus::Loading),
        }
    }

    pub(super) fn restarting(&mut self) {
        self.initial = Arc::new([]);
        self.status = Status::Watching(PodWatchStatus::Loading);
    }

    fn apply(&mut self, update: PodWatchState) {
        // Status-only updates retain the initial Arc until the backend publishes a snapshot.
        if !Arc::ptr_eq(&update.pods, &self.initial) {
            self.snapshot = Some(update.pods);
        }
        self.status = Status::Watching(update.status);
    }

    fn stop(&mut self, error: Option<PodWatchError>) {
        if self.stopped() {
            return;
        }
        self.status = match error {
            Some(error) => Status::Watching(PodWatchStatus::Failed(error)),
            None => Status::Stopped,
        };
    }

    pub(super) fn snapshot(&self) -> Option<&[PodSummary]> {
        self.snapshot.as_deref()
    }

    pub(super) fn label(&self) -> &'static str {
        match self.status {
            Status::Watching(PodWatchStatus::Loading) => "Pods · Loading",
            Status::Watching(PodWatchStatus::Live) => "Pods · Live",
            Status::Watching(PodWatchStatus::Stale(_)) => "Pods · Stale",
            Status::Watching(PodWatchStatus::Failed(_)) | Status::Stopped => "Pods · Stopped",
        }
    }

    pub(super) fn stopped(&self) -> bool {
        matches!(
            self.status,
            Status::Watching(PodWatchStatus::Failed(_)) | Status::Stopped
        )
    }

    pub(super) fn message(&self) -> Option<String> {
        match self.status {
            Status::Watching(PodWatchStatus::Stale(error)) => {
                Some(format!("{error} Reconnecting…"))
            }
            Status::Watching(PodWatchStatus::Failed(error)) => Some(error.to_string()),
            Status::Stopped => Some("The pod watch ended. Restart it to load pods again.".into()),
            _ => None,
        }
    }
}

fn watch_channel() -> (watch::Sender<PodWatchState>, watch::Receiver<PodWatchState>) {
    watch::channel(PodWatchState {
        pods: Arc::new([]),
        ..PodWatchState::default()
    })
}

impl Browser {
    pub(super) fn watch_pods<Work>(
        &mut self,
        watch: impl FnOnce(watch::Sender<PodWatchState>) -> Work,
        cx: &mut Context<Self>,
    ) where
        Work: Future<Output = Result<(), PodWatchError>> + Send + 'static,
    {
        let (updates, mut receiver) = watch_channel();
        let initial = receiver.borrow().pods.clone();
        let snapshot = match &self.view {
            BrowserView::Ready(Resources::Pods(pods)) => pods.snapshot.clone(),
            _ => None,
        };
        self.view = BrowserView::Ready(Resources::Pods(PodWatchView::new(
            initial.clone(),
            snapshot,
        )));
        let response = run_on_tokio(self.runtime.handle(), watch(updates));
        self.request = Some(cx.spawn(async move |this, cx| {
            while receiver.changed().await.is_ok() {
                let update = receiver.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        this.update_pod_watch(&initial, cx, |pods| pods.apply(update))
                    })
                    .ok()
                    != Some(true)
                {
                    return;
                }
            }
            let error = response.await.ok().and_then(Result::err);
            let _ = this.update(cx, |this, cx| {
                this.update_pod_watch(&initial, cx, |pods| pods.stop(error));
            });
        }));
        cx.notify();
    }

    fn update_pod_watch(
        &mut self,
        initial: &Arc<[PodSummary]>,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut PodWatchView),
    ) -> bool {
        if let BrowserView::Ready(Resources::Pods(pods)) = &mut self.view
            && Arc::ptr_eq(&pods.initial, initial)
        {
            update(pods);
            if let (Some(panel), Some(rows)) = (&self.pod, pods.snapshot()) {
                panel.update(cx, |panel, cx| {
                    if panel.reconcile_target(rows) {
                        cx.notify();
                    }
                });
            }
            cx.notify();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{PodWatchView, watch_channel};
    use lente_kube::{
        pod_watch::{PodWatchError, PodWatchStatus},
        pods::PodSummary,
    };

    #[tokio::test]
    async fn retains_the_snapshot_until_a_replacement_arrives_even_when_empty() {
        let (send, mut receive) = watch_channel();
        let initial = receive.borrow().pods.clone();
        let mut view = PodWatchView::new(initial.clone(), None);
        send.send_modify(|state| {
            state.pods = vec![PodSummary {
                name: "old-pod".into(),
                uid: Some("old-uid".into()),
                namespace: "team".into(),
                status: "Running".into(),
                restarts: 0,
            }]
            .into();
            state.status = PodWatchStatus::Live;
        });
        receive.changed().await.unwrap();
        view.apply(receive.borrow_and_update().clone());
        assert_eq!(view.label(), "Pods · Live");
        send.send_modify(|state| state.status = PodWatchStatus::Stale(PodWatchError::Disconnected));
        receive.changed().await.unwrap();
        view.apply(receive.borrow_and_update().clone());
        assert_eq!(view.label(), "Pods · Stale");
        assert_eq!(view.snapshot().unwrap()[0].name, "old-pod");
        drop(receive);
        send.closed().await;

        // A fresh watch has its own initial Arc. A failure before listing cannot clear old rows.
        let (send, mut receive) = watch_channel();
        let restart_initial = receive.borrow().pods.clone();
        assert!(!Arc::ptr_eq(&initial, &restart_initial));
        let retained = view.snapshot;
        let mut view = PodWatchView::new(restart_initial, retained);
        send.send_modify(|state| state.status = PodWatchStatus::Stale(PodWatchError::Timeout));
        receive.changed().await.unwrap();
        view.apply(receive.borrow_and_update().clone());
        assert_eq!(view.snapshot().unwrap()[0].name, "old-pod");

        send.send_modify(|state| {
            state.pods = std::iter::empty().collect();
            state.status = PodWatchStatus::Live;
        });
        receive.changed().await.unwrap();
        view.apply(receive.borrow_and_update().clone());
        assert!(view.snapshot().unwrap().is_empty());
        view.stop(Some(PodWatchError::Forbidden));
        assert!(view.stopped());
        assert!(view.message().unwrap().contains("Permission denied"));
    }
}
