use std::{future::Future, time::Duration};

use gpui_kit::{AnyElement, Context, component::alert::Alert, prelude::*};
use lente_kube::{
    event_watch::{EventWatchError, EventWatchState},
    resources::{EventSummary, ResourceListError},
};
use tokio::sync::{mpsc, watch};

use super::{Browser, BrowserView, CsvExport, EventScope, ResourceKind, Resources, run_on_tokio};

const POLL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct EventsRefresh {
    wake: Option<mpsc::Sender<()>>,
    stale: Option<String>,
    live: bool,
    fallback: Option<String>,
}

impl EventsRefresh {
    pub(super) fn request_now(&self) -> bool {
        let Some(wake) = &self.wake else {
            return false;
        };
        !matches!(
            wake.try_send(()),
            Err(mpsc::error::TrySendError::Closed(()))
        )
    }

    pub(super) fn is_stale(&self) -> bool {
        self.stale.is_some()
    }

    pub(super) fn notice(&self) -> Option<AnyElement> {
        if self.live {
            return Some(
                gpui_kit::div()
                    .child("Events watch · Live")
                    .into_any_element(),
            );
        }
        self.stale
            .as_ref()
            .map(|error| {
                Alert::warning(
                    "events-snapshot-stale",
                    format!("{error} CSV export resumes after a successful refresh."),
                )
                .title("Events snapshot is stale")
                .into_any_element()
            })
            .or_else(|| {
                self.fallback.as_ref().map(|error| {
                    Alert::info(
                        "events-watch-fallback",
                        format!("{error} Using 60-second snapshot polling."),
                    )
                    .title("Events watch unavailable")
                    .into_any_element()
                })
            })
    }

    fn receive_watch(
        &mut self,
        view: &mut BrowserView,
        scope: EventScope,
        update: EventWatchState,
    ) {
        if let Some(rows) = update.rows {
            *view = BrowserView::Ready(Resources::Events(scope, rows.to_vec()));
        }
        self.live = update.live;
        self.stale = if !update.live
            && matches!(view, BrowserView::Ready(Resources::Events(previous, _)) if *previous == scope)
        {
            Some(
                update
                    .stale
                    .unwrap_or_else(|| "Connecting to the Events watch.".into()),
            )
        } else {
            None
        };
    }

    fn watch_unavailable(&mut self, reason: String) {
        if self.is_stale() {
            self.stale = Some(reason.clone());
        }
        self.fallback = Some(reason);
    }

    fn complete(
        &mut self,
        view: &mut BrowserView,
        scope: EventScope,
        result: Result<Vec<EventSummary>, ResourceListError>,
    ) -> bool {
        self.stale = None;
        match result {
            Ok(rows) => {
                *view = BrowserView::Ready(Resources::Events(scope, rows));
                true
            }
            Err(error) => {
                let retry = matches!(
                    error,
                    ResourceListError::Connection
                        | ResourceListError::Timeout(_)
                        | ResourceListError::RateLimited
                        | ResourceListError::SnapshotExpired("events")
                        | ResourceListError::Api {
                            status: 408 | 429 | 500..=599,
                            ..
                        }
                );
                if retry
                    && matches!(view, BrowserView::Ready(Resources::Events(previous, _)) if *previous == scope)
                {
                    self.stale = Some(error.to_string());
                } else {
                    *view = BrowserView::ResourceError(error);
                }
                retry
            }
        }
    }
}

impl Browser {
    pub(super) fn fetch_events<F, W>(
        &mut self,
        scope: EventScope,
        mut fetch: impl FnMut() -> F + 'static,
        mut watch_events: impl FnMut(watch::Sender<EventWatchState>) -> W + 'static,
        cx: &mut Context<Self>,
    ) where
        F: Future<Output = Result<Vec<EventSummary>, ResourceListError>> + Send + 'static,
        W: Future<Output = Result<(), EventWatchError>> + Send + 'static,
    {
        let revision = self.resource_revision;
        let runtime = self.runtime.handle().clone();
        let executor = cx.background_executor().clone();
        let (wake, mut manual) = mpsc::channel(1);
        self.events_refresh.wake = Some(wake);
        let current = move |browser: &Browser| {
            browser.resource_revision == revision
                && browser.kind == ResourceKind::Events
                && browser.event_scope == scope
        };
        self.request = Some(cx.spawn(async move |this, cx| {
            loop {
                let (updates, mut receiver) = watch::channel(EventWatchState::default());
                let mut stale_revision = 0;
                let response = run_on_tokio(&runtime, watch_events(updates));
                let restart = loop {
                    tokio::select! {
                        biased;
                        request = manual.recv() => {
                            if request.is_none() { return; }
                            break true;
                        }
                        update = receiver.changed() => {
                            if update.is_err() { break false; }
                            let update = receiver.borrow_and_update().clone();
                            let crossed_stale = stale_revision != update.stale_revision;
                            stale_revision = update.stale_revision;
                            if this.update(cx, |this, cx| {
                                if !current(this) { return false; }
                                this.events_refresh.receive_watch(&mut this.view, scope, update);
                                if crossed_stale || this.events_refresh.is_stale() {
                                    this.csv_export = CsvExport::default();
                                }
                                cx.notify();
                                true
                            }).ok() != Some(true) {
                                return;
                            }
                        }
                    }
                };
                drop(receiver);
                if this
                    .update(cx, |this, cx| {
                        if !current(this) {
                            return false;
                        }
                        this.events_refresh.receive_watch(
                            &mut this.view,
                            scope,
                            EventWatchState::default(),
                        );
                        if this.events_refresh.is_stale() {
                            this.csv_export = CsvExport::default();
                        }
                        cx.notify();
                        true
                    })
                    .ok()
                    != Some(true)
                {
                    return;
                }

                let result = response.await;
                if restart {
                    continue;
                }
                let reason = match result {
                    Ok(Err(error)) => error.to_string(),
                    _ => "The Events watch ended.".into(),
                };
                if this
                    .update(cx, |this, cx| {
                        if !current(this) {
                            return false;
                        }
                        this.events_refresh.watch_unavailable(reason);
                        cx.notify();
                        true
                    })
                    .ok()
                    != Some(true)
                {
                    return;
                }
                break;
            }
            loop {
                let result = run_on_tokio(&runtime, fetch()).await;
                let keep_polling = this
                    .update(cx, |this, cx| {
                        if !current(this) {
                            return false;
                        }
                        if !matches!(&result, Ok(Ok(_))) {
                            this.csv_export = CsvExport::default();
                        }
                        let keep_polling = match result {
                            Ok(result) => {
                                this.events_refresh.complete(&mut this.view, scope, result)
                            }
                            Err(_) => {
                                this.events_refresh.stale = None;
                                this.view = BrowserView::Problem(
                                    "Could not load events",
                                    "Refresh to try again.",
                                );
                                false
                            }
                        };
                        if !keep_polling {
                            this.events_refresh.wake = None;
                            this.events_refresh.fallback = None;
                        }
                        cx.notify();
                        keep_polling
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    return;
                }
                tokio::select! {
                    biased;
                    request = manual.recv() => {
                        if request.is_none() {
                            return;
                        }
                    }
                    () = executor.timer(POLL_INTERVAL) => {}
                }
            }
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserView, EventScope, EventSummary, EventWatchError, EventWatchState, EventsRefresh,
        ResourceListError, Resources, mpsc,
    };

    #[test]
    fn transient_errors_keep_only_a_prior_snapshot_in_the_same_scope() {
        let mut refresh = EventsRefresh::default();
        let scope = EventScope::AllNamespaces;
        let mut view = BrowserView::LoadingResources;
        assert!(refresh.complete(&mut view, scope, Err(ResourceListError::Timeout("events"))));
        assert!(matches!(
            view,
            BrowserView::ResourceError(ResourceListError::Timeout("events"))
        ));
        assert!(!refresh.is_stale());

        let prior = EventSummary {
            name: "prior".into(),
            namespace: "team".into(),
            reason: "Scheduled".into(),
            event_type: "Normal".into(),
            object_name: "pod".into(),
            object_kind: "Pod".into(),
            message: String::new(),
            time: String::new(),
        };
        assert!(refresh.complete(&mut view, scope, Ok(vec![prior.clone()])));
        assert!(refresh.complete(
            &mut view,
            scope,
            Err(ResourceListError::SnapshotExpired("events"))
        ));
        assert!(matches!(
            &view,
            BrowserView::Ready(Resources::Events(EventScope::AllNamespaces, rows)) if rows == &[prior]
        ));
        assert!(refresh.is_stale());

        assert!(refresh.complete(&mut view, scope, Ok(Vec::new())));
        assert!(!refresh.is_stale());

        assert!(refresh.complete(
            &mut view,
            EventScope::ActiveNamespace,
            Err(ResourceListError::Connection)
        ));
        assert!(!refresh.is_stale());
        assert!(matches!(
            view,
            BrowserView::ResourceError(ResourceListError::Connection)
        ));
    }

    #[test]
    fn denial_and_incomplete_lists_clear_rows_and_stop_automatic_refresh() {
        for error in [
            ResourceListError::Forbidden {
                resource: "events",
                scope: "at cluster scope",
            },
            ResourceListError::SnapshotTooLarge("events"),
        ] {
            let mut refresh = EventsRefresh::default();
            let scope = EventScope::AllNamespaces;
            let mut view = BrowserView::Ready(Resources::Events(scope, Vec::new()));
            assert!(!refresh.complete(&mut view, scope, Err(error)));
            assert!(matches!(view, BrowserView::ResourceError(_)));
            assert!(!refresh.is_stale());
        }
    }
    #[test]
    fn manual_refresh_requests_coalesce_and_stop_after_scope_closes() {
        let (wake, mut manual) = mpsc::channel(1);
        let refresh = EventsRefresh {
            wake: Some(wake),
            ..EventsRefresh::default()
        };
        assert!(refresh.request_now());
        assert!(refresh.request_now());
        assert_eq!(manual.try_recv(), Ok(()));
        assert_eq!(manual.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        drop(manual);
        assert!(!refresh.request_now());
    }
    #[test]
    fn watch_denial_keeps_csv_disabled_until_same_scope_poll_succeeds() {
        let mut refresh = EventsRefresh::default();
        let scope = EventScope::AllNamespaces;
        let mut view = BrowserView::LoadingResources;
        refresh.receive_watch(
            &mut view,
            scope,
            EventWatchState {
                rows: Some(Vec::new().into()),
                ..EventWatchState::default()
            },
        );
        assert!(refresh.is_stale());
        refresh.watch_unavailable(EventWatchError::Forbidden.to_string());
        assert!(refresh.is_stale());
        assert!(refresh.fallback.is_some());
        assert!(refresh.complete(&mut view, scope, Ok(Vec::new())));
        assert!(!refresh.is_stale());
        assert!(matches!(
            view,
            BrowserView::Ready(Resources::Events(EventScope::AllNamespaces, _))
        ));
    }
}
