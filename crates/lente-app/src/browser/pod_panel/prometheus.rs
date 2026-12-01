use std::time::{Duration, SystemTime};

use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable,
    alert::Alert,
    button::Button,
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    table::{Table, TableBody, TableHead, TableHeader, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    prometheus_history::{HistoryRange, PodHistory, PodHistoryTarget, ServiceProxySource},
    resources::{ServiceSummary, valid_resource_uid},
};

use super::{Details, PodPanel, PodTarget, loading, run_on_tokio};
use crate::browser::{
    namespace_override,
    resources::{cell, name_cell},
    scroll_table,
    service_panel::tcp_ports,
};

pub(super) const PROMETHEUS_TAB: usize = 4;

#[derive(Clone)]
struct SourceChoice(ServiceProxySource);

impl SearchableListItem for SourceChoice {
    type Value = ServiceProxySource;

    fn title(&self) -> SharedString {
        format!("{}:{} TCP", self.0.name, self.0.port).into()
    }

    fn value(&self) -> &ServiceProxySource {
        &self.0
    }
}

fn source_choices(namespace: &str, services: &[ServiceSummary]) -> Vec<SourceChoice> {
    let mut sources = services
        .iter()
        .filter_map(|service| {
            let uid = service
                .uid
                .as_deref()
                .filter(|uid| valid_resource_uid(uid))?;
            (service.namespace == namespace
                && service.service_type != "ExternalName"
                && service.external_name.as_deref().is_none_or(str::is_empty)
                && namespace_override(&service.name) == Ok(Some(service.name.as_str())))
            .then_some((service, uid))
        })
        .flat_map(|(service, uid)| {
            tcp_ports(service).into_iter().map(move |port| {
                SourceChoice(ServiceProxySource {
                    namespace: namespace.into(),
                    name: service.name.clone(),
                    uid: uid.into(),
                    port,
                })
            })
        })
        .collect::<Vec<_>>();
    sources.sort_unstable_by(|a, b| (&a.0.name, a.0.port).cmp(&(&b.0.name, b.0.port)));
    sources
        .chunk_by(|a, b| a.0.name == b.0.name && a.0.port == b.0.port)
        .filter_map(|choices| match choices {
            [choice] => Some(choice.clone()),
            _ => None,
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    Hour,
    SixHours,
    Day,
}

impl Period {
    const ALL: [Self; 3] = [Self::Hour, Self::SixHours, Self::Day];

    fn label(self) -> &'static str {
        match self {
            Self::Hour => "Last hour",
            Self::SixHours => "Last 6 hours",
            Self::Day => "Last 24 hours",
        }
    }

    fn range(self, now: SystemTime) -> Option<HistoryRange> {
        let (hours, step_seconds) = match self {
            Self::Hour => (1, 60),
            Self::SixHours => (6, 120),
            Self::Day => (24, 300),
        };
        let elapsed = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        let end = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(elapsed.as_secs()))?;
        Some(HistoryRange {
            start: end
                .checked_sub(Duration::from_hours(hours))?
                .try_into()
                .ok()?,
            end: end.try_into().ok()?,
            step_seconds,
        })
    }
}

#[derive(Default)]
enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

#[derive(Default)]
struct Query {
    source: Option<ServiceProxySource>,
    period: Option<Period>,
    trusted: bool,
    missing: bool,
    revision: u64,
    history: Load<PodHistory>,
}

impl Query {
    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.history = Load::Idle;
    }

    fn selection(&self, revision: u64) -> Option<(&ServiceProxySource, Period)> {
        if !self.trusted
            || self.missing
            || self.revision != revision
            || matches!(self.history, Load::Loading)
        {
            return None;
        }
        Some((self.source.as_ref()?, self.period?))
    }

    fn complete(&mut self, revision: u64, result: Result<PodHistory, String>) -> bool {
        if self.revision != revision || !matches!(self.history, Load::Loading) {
            return false;
        }
        self.history = match result {
            Ok(history) => Load::Ready(history),
            Err(error) => Load::Failed(error),
        };
        true
    }
}

pub(super) struct PrometheusView {
    namespace: Entity<InputState>,
    picker: Entity<SelectState<SearchableVec<SourceChoice>>>,
    sources: Load<Vec<SourceChoice>>,
    query: Query,
    task: Option<Task<()>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl PrometheusView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<PodPanel>) -> Self {
        let namespace = cx.new(|cx| InputState::new(window, cx).placeholder("Service namespace"));
        let picker = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let subscriptions = [
            cx.subscribe(&namespace, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.prometheus.clear_sources();
                    cx.notify();
                }
            }),
            cx.subscribe(&picker, |this, _, SelectEvent::Confirm(source), cx| {
                let state = &mut this.prometheus;
                if this.tab != PROMETHEUS_TAB
                    || !matches!(&state.sources, Load::Ready(choices)
                        if source.as_ref().is_none_or(|source| choices.iter().any(|choice| &choice.0 == source)))
                    || state.query.source == *source
                {
                    return;
                }
                state.query.source.clone_from(source);
                state.query.trusted = false;
                state.cancel();
                cx.notify();
            }),
        ];
        Self {
            namespace,
            picker,
            sources: Load::Idle,
            query: Query::default(),
            task: None,
            scroll: ScrollHandle::default(),
            focus: cx.focus_handle().tab_stop(true),
            _subscriptions: subscriptions,
        }
    }

    fn clear_sources(&mut self) {
        self.cancel();
        self.sources = Load::Idle;
        self.query.source = None;
        self.query.trusted = false;
    }

    pub(super) fn cancel(&mut self) {
        self.task = None;
        if matches!(self.sources, Load::Loading) {
            self.sources = Load::Idle;
        }
        self.query.invalidate();
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub(super) fn set_missing(&mut self, missing: bool) -> bool {
        if self.query.missing == missing {
            return false;
        }
        self.query.missing = missing;
        if missing {
            self.cancel();
        }
        true
    }
}

impl PodTarget {
    fn history_target(&self, namespace: &str, reported_uid: &str) -> Option<PodHistoryTarget> {
        let uid = self
            .expected_uid
            .as_deref()
            .filter(|uid| *uid == reported_uid && valid_resource_uid(uid))?;
        Some(PodHistoryTarget {
            namespace: namespace.into(),
            name: self.name.clone(),
            uid: uid.into(),
        })
    }
}

impl PodPanel {
    fn history_target(&self) -> Option<PodHistoryTarget> {
        let Details::Ready { uid, .. } = &self.details else {
            return None;
        };
        self.target
            .history_target(self.access.namespace_name(), uid)
    }

    fn list_prometheus_sources(&mut self, revision: u64, window: &Window, cx: &mut Context<Self>) {
        if self.tab != PROMETHEUS_TAB
            || self.prometheus.query.missing
            || self.prometheus.query.revision != revision
            || self.history_target().is_none()
        {
            return;
        }
        let namespace = self.prometheus.namespace.read(cx).value();
        let Ok(Some(namespace)) = namespace_override(&namespace) else {
            return;
        };
        let namespace = namespace.to_owned();
        self.prometheus.clear_sources();
        self.prometheus.sources = Load::Loading;
        let revision = self.prometheus.query.revision;
        let access = self.access.clone();
        let response = run_on_tokio(&self.runtime, async move {
            let services = access.list_services_in_namespace(&namespace).await?;
            Ok(source_choices(&namespace, &services))
        });
        self.prometheus.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The Service list request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                let state = &mut this.prometheus;
                if state.query.revision != revision {
                    return;
                }
                state.sources = match result {
                    Ok(choices) => {
                        state.picker.update(cx, |picker, cx| {
                            picker.set_items(SearchableVec::from(choices.clone()), window, cx);
                            picker.set_selected_index(None, window, cx);
                        });
                        Load::Ready(choices)
                    }
                    Err(error) => Load::Failed(error),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn load_prometheus(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != PROMETHEUS_TAB {
            return;
        }
        let Some(pod) = self.history_target() else {
            return;
        };
        let state = &mut self.prometheus;
        let Some((source, period)) = state.query.selection(revision) else {
            return;
        };
        let source = source.clone();
        state.cancel();
        let Some(range) = period.range(SystemTime::now()) else {
            state.query.history =
                Load::Failed("Could not build the range from the system clock.".into());
            cx.notify();
            return;
        };
        state.query.history = Load::Loading;
        let revision = state.query.revision;
        let access = self.access.clone();
        let response = run_on_tokio(&self.runtime, async move {
            access.pod_history(&source, &pod, range).await
        });
        state.task = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The history request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.prometheus.query.complete(revision, result) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn prometheus_view(&self, cx: &Context<Self>) -> AnyElement {
        let state = &self.prometheus;
        if state.query.missing || self.history_target().is_none() {
            return Alert::info(
                "prometheus-pod-unavailable",
                "Select a current Pod with a verified UID to load history.",
            )
            .into_any_element();
        }
        let revision = state.query.revision;
        let namespace = state.namespace.read(cx).value();
        let list = match &state.sources {
            Load::Idle => div().into_any_element(),
            Load::Loading => loading("Listing Services…"),
            Load::Ready(choices) if choices.is_empty() => Alert::info(
                "prometheus-no-services",
                "No eligible TCP Service ports in this namespace.",
            )
            .into_any_element(),
            Load::Ready(_) => Select::new(&state.picker)
                .w(px(225.))
                .placeholder("Choose a Service and TCP port")
                .accessibility_label("Prometheus Service and TCP port")
                .into_any_element(),
            Load::Failed(error) => Alert::error("prometheus-services-error", error.clone())
                .title("Could not list Services")
                .into_any_element(),
        };
        let pane = div().flex().flex_col().gap_2()
            .child("Use a trusted single-cluster cAdvisor source with one scrape per container series. Prometheus attributes samples by namespace and Pod name. Queries leave a gap until the five-minute lookback fits within the current Pod’s lifetime.")
            .child(div().flex().flex_wrap().gap_2().items_center()
                .child(Input::new(&state.namespace).w(px(175.)).aria_label("Prometheus Service namespace"))
                .child(Button::new("list-prometheus-services").label("List Services")
                    .disabled(!matches!(namespace_override(&namespace), Ok(Some(_))) || matches!(state.sources, Load::Loading))
                    .on_click(cx.listener(move |this, _, window, cx| this.list_prometheus_sources(revision, window, cx))))
                .child(list))
            .when_some(state.query.source.as_ref(), |pane, source| {
                pane.child(format!("Context {:?} · Source {}/{}:{} TCP · UID {}", self.access.context_name(), source.namespace, source.name, source.port, source.uid))
                    .child(Checkbox::new("trust-prometheus-source")
                        .label("I trust this single-cluster cAdvisor source")
                        .checked(state.query.trusted)
                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                            if this.tab == PROMETHEUS_TAB && this.prometheus.query.revision == revision {
                                this.prometheus.query.trusted = *checked;
                                this.prometheus.cancel();
                                cx.notify();
                            }
                        })))
            })
            .child(div().flex().flex_wrap().gap_2()
                .children(Period::ALL.map(|period| {
                    Button::new(("prometheus-range", period as usize)).label(period.label())
                        .selected(state.query.period == Some(period))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.tab == PROMETHEUS_TAB && this.prometheus.query.period != Some(period) {
                                this.prometheus.query.period = Some(period);
                                if !matches!(this.prometheus.sources, Load::Loading) {
                                    this.prometheus.cancel();
                                }
                                cx.notify();
                            }
                        }))
                }))
                .child(Button::new("load-prometheus-history").label("Load history")
                    .disabled(state.query.selection(revision).is_none())
                    .on_click(cx.listener(move |this, _, _, cx| this.load_prometheus(revision, cx)))))
            .child(render_results(&state.query.history));
        div()
            .id("prometheus-history")
            .size_full()
            .overflow_scroll()
            .track_scroll(&state.scroll)
            .role(Role::Region)
            .aria_label("Prometheus Pod history")
            .track_focus(&state.focus)
            .border_1()
            .border_color(transparent_black())
            .focus(|style| style.border_color(cx.theme().ring))
            .on_key_down(cx.listener(|this, event, window, cx| {
                scroll_table(
                    &this.prometheus.scroll,
                    &this.prometheus.focus,
                    event,
                    window,
                    cx,
                );
            }))
            .child(pane)
            .into_any_element()
    }
}

fn sample_label(value: Option<f64>) -> String {
    value.map_or_else(|| "Unreported".into(), |value| value.to_string())
}

fn render_results(history: &Load<PodHistory>) -> AnyElement {
    let history = match history {
        Load::Idle => return div().into_any_element(),
        Load::Loading => return loading("Loading Prometheus history…"),
        Load::Failed(error) => {
            return Alert::error("prometheus-history-error", error.clone())
                .title("Could not load Prometheus history")
                .into_any_element();
        }
        Load::Ready(history) => history,
    };
    let cpu = px(130.);
    let memory = px(200.);
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(format!(
            "{} to {} · {} second steps · Pod created {}",
            history.range.start,
            history.range.end,
            history.range.step_seconds,
            history.pod_created_at
        ))
        .child(
            Table::new()
                .min_w(px(580.))
                .accessibility_label("Prometheus evaluation samples")
                .child(
                    TableHeader::new().child(
                        TableRow::new()
                            .child(TableHead::new().flex_1().child("Evaluation time (UTC)"))
                            .child(TableHead::new().w(cpu).flex_shrink_0().child("CPU (cores)"))
                            .child(
                                TableHead::new()
                                    .w(memory)
                                    .flex_shrink_0()
                                    .child("Memory working set (bytes)"),
                            ),
                    ),
                )
                .child(
                    TableBody::new().children(history.points.iter().map(|point| {
                        TableRow::new()
                            .child(name_cell(point.at.to_string()))
                            .child(cell(cpu, sample_label(point.cpu_cores)))
                            .child(cell(memory, sample_label(point.memory_working_set_bytes)))
                    })),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use lente_kube::resources::{ServicePortSummary, ServiceSummary};

    use super::{Load, Period, PodTarget, Query, sample_label, source_choices};

    fn service() -> ServiceSummary {
        ServiceSummary {
            namespace: "monitoring".into(),
            name: "prometheus".into(),
            uid: Some("source-uid".into()),
            service_type: "ClusterIP".into(),
            cluster_ip: None,
            external_name: None,
            ports: [(9090, "TCP"), (9091, "TCP"), (9091, "UDP"), (9092, "UDP")]
                .map(|(port, protocol)| ServicePortSummary {
                    port,
                    protocol: protocol.into(),
                    node_port: None,
                })
                .to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn sources_and_pods_require_exact_identity_and_tcp_ports() {
        let service = service();
        let choices = source_choices("monitoring", std::slice::from_ref(&service));
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].0.port, 9090);
        assert_eq!(choices[0].0.uid, "source-uid");
        assert!(source_choices("other", std::slice::from_ref(&service)).is_empty());
        assert!(source_choices("monitoring", &[service.clone(), service]).is_empty());

        let pod = PodTarget {
            name: "web".into(),
            expected_uid: Some("pod-uid".into()),
        };
        assert!(pod.history_target("team", "replacement").is_none());
        assert_eq!(
            pod.history_target("team", "pod-uid").unwrap().namespace,
            "team"
        );
    }

    #[test]
    fn history_requires_trust_source_and_range_and_discards_stale_results() {
        let mut query = Query::default();
        assert!(query.selection(query.revision).is_none());
        query.source = Some(source_choices("monitoring", &[service()]).remove(0).0);
        query.period = Some(Period::Day);
        assert!(query.selection(query.revision).is_none());
        query.trusted = true;
        assert!(query.selection(query.revision).is_some());
        let old = query.revision;
        query.history = Load::Loading;
        assert!(query.selection(old).is_none());
        query.invalidate();
        query.history = Load::Loading;
        assert!(!query.complete(old, Err("stale fixture".into())));
        assert!(query.complete(query.revision, Err("current fixture".into())));
        query.missing = true;
        assert!(query.selection(query.revision).is_none());
    }

    #[test]
    fn presets_fit_backend_bounds_and_keep_zero_distinct_from_gaps() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_123);
        for (period, hours, step) in [
            (Period::Hour, 1, 60),
            (Period::SixHours, 6, 120),
            (Period::Day, 24, 300),
        ] {
            let range = period.range(now).unwrap();
            assert_eq!(range.step_seconds, step);
            assert_eq!(
                range.end.as_second() - range.start.as_second(),
                hours * 3600
            );
            assert_eq!(range.end.subsec_nanosecond(), 0);
        }
        assert_eq!(sample_label(None), "Unreported");
        assert_eq!(sample_label(Some(0.0)), "0");
    }
}
