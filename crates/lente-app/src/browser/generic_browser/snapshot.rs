use std::{collections::HashMap, future::Future, sync::Arc};

use lente_kube::generic_resources::{
    GenericObjectSummary, ObjectDisplayMeta, ObjectWatchError, ObjectWatchState, ObjectWatchStatus,
};
use tokio::sync::{mpsc, watch};

use crate::browser::read_access::ListFailure;

#[derive(Default)]
pub(super) struct ObjectSnapshot {
    pub(super) rows: Option<Arc<[GenericObjectSummary]>>,
    pub(super) display: Arc<HashMap<String, ObjectDisplayMeta>>,
    pub(super) error: Option<String>,
    pub(super) refreshing: bool,
    pub(super) revision: u64,
    pub(super) watch_denied: bool,
    watch: Option<ObjectWatchStatus>,
}

impl ObjectSnapshot {
    pub(super) fn label(&self) -> &'static str {
        match &self.watch {
            Some(ObjectWatchStatus::Loading) if self.rows.is_some() => {
                return "Snapshot stale · Connecting watch…";
            }
            Some(ObjectWatchStatus::Loading) => return "Connecting resource watch…",
            Some(ObjectWatchStatus::Live) => return "Resource watch · Live",
            Some(ObjectWatchStatus::Stale(_)) => return "Resource watch · Stale",
            Some(ObjectWatchStatus::Failed(_)) => return "Resource watch · Stopped",
            None => {}
        }
        match (self.rows.is_some(), self.refreshing, self.error.is_some()) {
            (true, true, true) => "Snapshot stale · Refreshing…",
            (true, false, true) => "Snapshot stale",
            (true, true, false) => "Refreshing snapshot…",
            (true, false, false) => "Snapshot loaded",
            (false, true, _) => "Requesting snapshot…",
            (false, false, _) => "Snapshot unavailable",
        }
    }

    pub(super) fn export_freshness(&self) -> &'static str {
        match &self.watch {
            Some(ObjectWatchStatus::Live) => "Live",
            Some(_) => "Stale",
            None if self.error.is_some() || self.refreshing => "Stale",
            None => "Snapshot",
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Self {
            revision: self.revision.wrapping_add(1),
            ..Self::default()
        };
    }

    pub(super) fn restart(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.refreshing = true;
        self.watch = None;
        self.revision
    }

    pub(super) fn start_watch(&mut self) -> u64 {
        let revision = self.restart();
        self.watch = Some(ObjectWatchStatus::Loading);
        revision
    }

    pub(super) fn receive_watch(&mut self, revision: u64, update: ObjectWatchState) -> bool {
        if revision != self.revision || self.watch.is_none() {
            return false;
        }
        if update.objects.is_some() {
            self.rows = update.objects;
            self.display = update.display;
        }
        self.refreshing = matches!(update.status, ObjectWatchStatus::Loading);
        self.watch = Some(update.status);
        true
    }

    pub(super) fn finish_watch(&mut self, revision: u64, error: Arc<ObjectWatchError>) -> bool {
        if revision != self.revision || self.watch.is_none() {
            return false;
        }
        self.refreshing = false;
        self.watch_denied = matches!(error.as_ref(), ObjectWatchError::Forbidden);
        self.watch = (!self.watch_denied).then_some(ObjectWatchStatus::Failed(error));
        self.watch_denied
    }

    pub(super) fn watch_error(&self) -> Option<&ObjectWatchError> {
        match &self.watch {
            Some(ObjectWatchStatus::Stale(error) | ObjectWatchStatus::Failed(error)) => Some(error),
            _ => None,
        }
    }

    pub(super) fn contains(&self, object: &GenericObjectSummary) -> bool {
        self.rows.as_ref().is_some_and(|rows| rows.contains(object))
    }

    pub(super) fn begin_poll(&mut self, revision: u64) -> bool {
        if revision != self.revision || self.watch.is_some() || self.refreshing {
            return false;
        }
        self.refreshing = true;
        true
    }

    pub(super) fn complete_with_display(
        &mut self,
        revision: u64,
        result: Result<
            (
                Vec<GenericObjectSummary>,
                HashMap<String, ObjectDisplayMeta>,
            ),
            ListFailure,
        >,
    ) -> bool {
        if revision != self.revision || self.watch.is_some() || !self.refreshing {
            return false;
        }
        self.refreshing = false;
        match result {
            Ok((rows, display)) => {
                self.rows = Some(rows.into());
                self.display = Arc::new(display);
                self.error = None;
                true
            }
            Err(error) => {
                if !error.retryable {
                    self.rows = None;
                    self.display = Arc::new(HashMap::new());
                }
                self.error = Some(error.message);
                error.retryable
            }
        }
    }

    #[cfg(test)]
    pub(super) fn complete(
        &mut self,
        revision: u64,
        result: Result<Vec<GenericObjectSummary>, ListFailure>,
    ) -> bool {
        self.complete_with_display(revision, result.map(|rows| (rows, HashMap::new())))
    }
}

pub(super) async fn watch_with_restarts<F>(
    updates: watch::Sender<ObjectWatchState>,
    mut restart: mpsc::Receiver<()>,
    mut run: impl FnMut(watch::Sender<ObjectWatchState>) -> F,
) -> Result<(), Arc<ObjectWatchError>>
where
    F: Future<Output = Result<(), Arc<ObjectWatchError>>>,
{
    loop {
        updates.send_replace(ObjectWatchState::default());
        tokio::select! {
            biased;
            signal = restart.recv() => {
                if signal.is_none() {
                    return Ok(());
                }
            }
            result = run(updates.clone()) => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lente_kube::{generic_resources::GenericResourceError, resources::ResourceListError};

    fn row(uid: &str) -> GenericObjectSummary {
        GenericObjectSummary {
            name: "settings".into(),
            namespace: Some("team".into()),
            uid: Some(uid.into()),
        }
    }

    #[test]
    fn transient_failure_keeps_the_prior_success_until_refresh_recovers() {
        let mut snapshot = ObjectSnapshot::default();
        let revision = snapshot.restart();
        assert!(snapshot.complete(revision, Ok(vec![row("prior")])));
        assert!(snapshot.begin_poll(revision));
        assert!(!snapshot.begin_poll(revision));
        let timeout = GenericResourceError::from(ResourceListError::Timeout("objects"));
        let message = timeout.to_string();
        assert!(snapshot.complete(revision, Err(timeout.into())));
        assert_eq!(snapshot.rows.as_deref(), Some([row("prior")].as_slice()));
        assert_eq!(snapshot.error.as_deref(), Some(message.as_str()));
        assert_eq!(snapshot.label(), "Snapshot stale");
        assert!(snapshot.begin_poll(revision));
        assert_eq!(snapshot.label(), "Snapshot stale · Refreshing…");
        assert!(snapshot.complete(revision, Ok(Vec::new())));
        assert_eq!(snapshot.rows.as_deref(), Some([].as_slice()));
        assert!(snapshot.error.is_none());

        assert!(snapshot.begin_poll(revision));
        let denied = GenericResourceError::Forbidden("list");
        let message = denied.to_string();
        assert!(!snapshot.complete(revision, Err(denied.into())));
        assert!(snapshot.rows.is_none());
        assert_eq!(snapshot.error.as_deref(), Some(message.as_str()));
    }

    #[test]
    fn superseded_results_and_timers_cannot_restore_an_old_scope() {
        let mut snapshot = ObjectSnapshot::default();
        let old_scope = snapshot.restart();
        assert!(snapshot.complete(old_scope, Ok(vec![row("prior")])));
        assert!(snapshot.begin_poll(old_scope));

        snapshot.clear();
        assert!(snapshot.rows.is_none());
        assert!(snapshot.error.is_none());
        let old_request = snapshot.restart();
        let current_request = snapshot.restart();

        assert!(!snapshot.begin_poll(old_scope));
        assert!(!snapshot.complete(old_scope, Ok(vec![row("late")])));
        assert!(!snapshot.complete(old_request, Err(GenericResourceError::ListExpired.into())));
        assert!(snapshot.refreshing);
        assert!(snapshot.complete(current_request, Ok(vec![row("current")])));
        assert_eq!(snapshot.rows.as_deref(), Some([row("current")].as_slice()));
        assert!(snapshot.error.is_none());
    }

    #[test]
    fn watch_updates_preserve_exact_selection_and_fall_back_only_after_denial() {
        let mut snapshot = ObjectSnapshot::default();
        let revision = snapshot.start_watch();
        let selected = row("original");
        let live = ObjectWatchState {
            objects: Some(vec![selected.clone()].into()),
            status: ObjectWatchStatus::Live,
            ..ObjectWatchState::default()
        };
        assert!(snapshot.receive_watch(revision, live.clone()));
        assert!(snapshot.contains(&selected));
        assert!(!snapshot.begin_poll(revision));
        assert!(snapshot.receive_watch(
            revision,
            ObjectWatchState {
                objects: None,
                status: ObjectWatchStatus::Stale(Arc::new(ObjectWatchError::Disconnected)),
                ..ObjectWatchState::default()
            }
        ));
        assert_eq!(snapshot.label(), "Resource watch · Stale");
        assert!(snapshot.contains(&selected));

        let replacement = row("replacement");
        assert!(snapshot.receive_watch(
            revision,
            ObjectWatchState {
                objects: Some(vec![replacement.clone()].into()),
                status: ObjectWatchStatus::Live,
                ..ObjectWatchState::default()
            }
        ));
        assert!(!snapshot.contains(&selected));
        assert!(snapshot.contains(&replacement));

        assert!(snapshot.finish_watch(revision, Arc::new(ObjectWatchError::Forbidden)));
        let poll = snapshot.restart();
        assert!(snapshot.watch_denied);
        assert!(!snapshot.receive_watch(revision, live.clone()));
        assert!(snapshot.contains(&replacement));
        assert!(snapshot.complete(poll, Ok(Vec::new())));

        snapshot.clear();
        let current = snapshot.start_watch();
        assert!(!snapshot.watch_denied);
        assert!(!snapshot.receive_watch(revision, live));
        assert!(snapshot.rows.is_none());
        assert!(!snapshot.finish_watch(current, Arc::new(ObjectWatchError::Unauthorized)));
        assert_eq!(snapshot.label(), "Resource watch · Stopped");
        assert!(!snapshot.watch_denied);
    }

    #[tokio::test]
    async fn manual_restart_drops_the_previous_watch_before_opening_the_next() {
        use std::{future::pending, time::Duration};
        use tokio::sync::oneshot;

        tokio::time::timeout(Duration::from_secs(1), async {
            let (updates, mut states) = watch::channel(ObjectWatchState::default());
            let (restart, commands) = mpsc::channel(1);
            let (first_guard, released) = oneshot::channel::<()>();
            let mut first = Some(first_guard);
            let mut released = Some(released);
            let work = tokio::spawn(watch_with_restarts(updates, commands, move |updates| {
                let guard = first.take();
                let previous = if guard.is_none() {
                    released.take()
                } else {
                    None
                };
                async move {
                    if let Some(guard) = guard {
                        updates.send_modify(|state| state.status = ObjectWatchStatus::Live);
                        pending::<()>().await;
                        drop(guard);
                    }
                    let mut previous = previous.expect("replacement watch");
                    assert_eq!(
                        previous.try_recv(),
                        Err(oneshot::error::TryRecvError::Closed)
                    );
                    Err(Arc::new(ObjectWatchError::Forbidden))
                }
            }));
            states
                .wait_for(|state| matches!(state.status, ObjectWatchStatus::Live))
                .await
                .unwrap();
            restart.send(()).await.unwrap();
            let result = work.await.unwrap().unwrap_err();
            assert!(matches!(result.as_ref(), ObjectWatchError::Forbidden));
        })
        .await
        .unwrap();
    }
}
