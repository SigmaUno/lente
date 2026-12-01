use std::time::{Duration, SystemTime};

use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, StyledExt,
    alert::Alert,
    button::Button,
    scroll::Scrollbar,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    opencost::{AllocationWindow, NamespaceAllocation, OpenCostService},
    resources::valid_resource_uid,
};
use tokio::runtime::Handle;

use super::{DetailState, ServicePanel, ServiceSummary, loading, same_service, scroll_table};
use crate::browser::{read_access::ReadAccess, run_on_tokio};

pub(super) const OPENCOST_TAB: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    Hour,
    Day,
    Week,
}

impl Period {
    const ALL: [Self; 3] = [Self::Hour, Self::Day, Self::Week];

    fn label(self) -> &'static str {
        match self {
            Self::Hour => "Last hour",
            Self::Day => "Last 24 hours",
            Self::Week => "Last 7 days",
        }
    }

    fn window(self, now: SystemTime) -> Option<AllocationWindow> {
        let duration = match self {
            Self::Hour => Duration::from_hours(1),
            Self::Day => Duration::from_hours(24),
            Self::Week => Duration::from_hours(7 * 24),
        };
        let elapsed = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        let end = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(elapsed.as_secs()))?;
        let start = end.checked_sub(duration)?;
        Some(AllocationWindow {
            start: start.try_into().ok()?,
            end: end.try_into().ok()?,
        })
    }
}

#[derive(Default)]
enum Load {
    #[default]
    Idle,
    Loading(AllocationWindow),
    Ready(AllocationWindow, Vec<NamespaceAllocation>),
    Failed(String),
}

#[derive(Default)]
struct Query {
    port: Option<u16>,
    period: Option<Period>,
    revision: u64,
    load: Load,
    task: Option<Task<()>>,
}

impl Query {
    fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.task = None;
        self.load = Load::Idle;
    }

    fn complete(
        &mut self,
        revision: u64,
        result: Result<Vec<NamespaceAllocation>, String>,
    ) -> bool {
        let Load::Loading(window) = self.load else {
            return false;
        };
        if self.revision != revision {
            return false;
        }
        self.load = match result {
            Ok(rows) => Load::Ready(window, rows),
            Err(message) => Load::Failed(message),
        };
        true
    }

    fn choices(&self, revision: u64) -> Option<(u16, Period)> {
        if self.revision != revision || matches!(self.load, Load::Loading(_)) {
            return None;
        }
        Some((self.port?, self.period?))
    }
}

pub(super) struct OpenCostView {
    access: ReadAccess,
    runtime: Handle,
    port_picker: Entity<SelectState<SearchableVec<String>>>,
    ports: Vec<u16>,
    query: Query,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _port_subscription: Subscription,
}

impl OpenCostView {
    pub(super) fn new(
        access: ReadAccess,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<ServicePanel>,
    ) -> Self {
        let port_picker = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let port_subscription =
            cx.subscribe(&port_picker, |this, _, SelectEvent::Confirm(port), cx| {
                if this.tab != OPENCOST_TAB {
                    return;
                }
                let view = &mut this.opencost;
                let selected = port
                    .as_deref()
                    .and_then(|value: &str| value.parse().ok())
                    .filter(|port| view.ports.contains(port));
                if selected != view.query.port {
                    view.query.port = selected;
                    view.clear();
                    cx.notify();
                }
            });
        Self {
            access,
            runtime,
            port_picker,
            ports: Vec::new(),
            query: Query::default(),
            scroll: ScrollHandle::default(),
            focus: cx.focus_handle().tab_stop(true),
            _port_subscription: port_subscription,
        }
    }

    pub(super) fn set_service(
        &mut self,
        selected: &ServiceSummary,
        service: &ServiceSummary,
        window: &mut Window,
        cx: &mut Context<ServicePanel>,
    ) {
        self.query.port = None;
        self.clear();
        self.ports = verified_uid(selected, service, self.access.namespace_name())
            .map_or_else(Vec::new, |_| tcp_ports(service));
        self.port_picker.update(cx, |picker, cx| {
            picker.set_items(
                SearchableVec::from(self.ports.iter().map(u16::to_string).collect::<Vec<_>>()),
                window,
                cx,
            );
            picker.set_selected_index(None, window, cx);
        });
    }

    pub(super) fn clear(&mut self) {
        self.query.clear();
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub(super) fn render(
        &self,
        selected: &ServiceSummary,
        service: &ServiceSummary,
        cx: &Context<ServicePanel>,
    ) -> AnyElement {
        let Some(uid) = verified_uid(selected, service, self.access.namespace_name()) else {
            return Alert::info(
                "opencost-no-source",
                "This Service cannot be used as an OpenCost source.",
            )
            .into_any_element();
        };
        if self.ports.is_empty() {
            return Alert::info(
                "opencost-no-ports",
                "This Service has no unambiguous TCP Service port.",
            )
            .into_any_element();
        }

        let revision = self.query.revision;
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(format!(
                "Context {:?} · Service {}/{} · UID {uid}",
                self.access.context_name(),
                service.namespace,
                service.name,
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        Select::new(&self.port_picker)
                            .w(px(172.))
                            .placeholder("Choose a TCP port")
                            .accessibility_label("OpenCost Service TCP port"),
                    )
                    .children(Period::ALL.map(|period| {
                        Button::new(("opencost-window", period as usize))
                            .label(period.label())
                            .selected(self.query.period == Some(period))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.tab == OPENCOST_TAB
                                    && this.opencost.query.period != Some(period)
                                {
                                    this.opencost.query.period = Some(period);
                                    this.opencost.clear();
                                    cx.notify();
                                }
                            }))
                    }))
                    .child(
                        Button::new("load-opencost")
                            .label("Load allocations")
                            .disabled(self.query.choices(revision).is_none())
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.load_opencost(revision, cx)),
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
                            .id("opencost-results")
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.scroll)
                            .role(Role::Region)
                            .aria_label("OpenCost allocation results")
                            .track_focus(&self.focus)
                            .border_1()
                            .border_color(transparent_black())
                            .focus(|style| style.border_color(theme.ring))
                            .on_key_down(cx.listener(|this, event, window, cx| {
                                scroll_table(
                                    &this.opencost.scroll,
                                    &this.opencost.focus,
                                    event,
                                    window,
                                    cx,
                                );
                            }))
                            .child(self.results()),
                    )
                    .child(Scrollbar::new(&self.scroll)),
            )
            .into_any_element()
    }

    fn results(&self) -> AnyElement {
        match &self.query.load {
            Load::Idle => div()
                .child("Choose a TCP port and time window, then load allocations.")
                .into_any_element(),
            Load::Loading(_) => loading("Loading OpenCost allocations…"),
            Load::Failed(error) => Alert::error("opencost-allocation-error", error.clone())
                .title("Could not load OpenCost allocations")
                .into_any_element(),
            Load::Ready(window, rows) => div()
                .flex()
                .flex_col()
                .gap_3()
                .p_2()
                .child(format!(
                    "Requested window · {} to {}",
                    window.start, window.end
                ))
                .when(rows.is_empty(), |view| {
                    view.child(Alert::info(
                        "opencost-empty",
                        "No namespace allocations were reported for this window.",
                    ))
                })
                .children(rows.iter().map(|row| {
                    let costs = &row.costs;
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().font_semibold().child(row.namespace.clone()))
                        .child(format!(
                            "Reported window · {} to {}",
                            row.window.start, row.window.end
                        ))
                        .child(
                            div().flex().flex_wrap().gap_3().children(
                                [
                                    ("Total", costs.total_cost),
                                    ("CPU", costs.cpu_cost),
                                    ("GPU", costs.gpu_cost),
                                    ("RAM", costs.ram_cost),
                                    ("Persistent volume", costs.pv_cost),
                                    ("Network", costs.network_cost),
                                    ("Load balancer", costs.load_balancer_cost),
                                    ("Shared", costs.shared_cost),
                                    ("External", costs.external_cost),
                                ]
                                .map(|(label, value)| format!("{label} · {}", cost_label(value))),
                            ),
                        )
                }))
                .into_any_element(),
        }
    }
}

impl ServicePanel {
    fn load_opencost(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.tab != OPENCOST_TAB {
            return;
        }
        let DetailState::Ready { summary, .. } = &self.state else {
            return;
        };
        let view = &mut self.opencost;
        let Some((port, period)) = view.query.choices(revision) else {
            return;
        };
        let Some(uid) = verified_uid(&self.selection, summary, view.access.namespace_name()) else {
            return;
        };
        if !view.ports.contains(&port) {
            return;
        }
        let Some(window) = period.window(SystemTime::now()) else {
            view.query.load = Load::Failed(
                "Could not determine the requested window from the system clock.".into(),
            );
            cx.notify();
            return;
        };
        let source = OpenCostService {
            namespace: summary.namespace.clone(),
            name: summary.name.clone(),
            uid: uid.into(),
            port,
        };
        let access = view.access.clone();
        view.clear();
        view.query.load = Load::Loading(window);
        let revision = view.query.revision;
        let response = run_on_tokio(&view.runtime, async move {
            access.namespace_allocations(&source, window).await
        });
        view.query.task = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.opencost.query.complete(revision, result) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

fn verified_uid<'a>(
    selected: &ServiceSummary,
    service: &'a ServiceSummary,
    namespace: &str,
) -> Option<&'a str> {
    if !same_service(selected, service)
        || service.namespace != namespace
        || service.service_type == "ExternalName"
        || service
            .external_name
            .as_deref()
            .is_some_and(|name| !name.is_empty())
    {
        return None;
    }
    service.uid.as_deref().filter(|uid| valid_resource_uid(uid))
}

pub(in crate::browser) fn tcp_ports(service: &ServiceSummary) -> Vec<u16> {
    let mut ports: Vec<_> = service
        .ports
        .iter()
        .filter_map(|port| {
            u16::try_from(port.port)
                .ok()
                .filter(|number| *number != 0)
                .map(|number| (number, port.protocol == "TCP"))
        })
        .collect();
    ports.sort_unstable_by_key(|&(number, _)| number);
    ports
        .chunk_by(|left, right| left.0 == right.0)
        .filter_map(|ports| match ports {
            [(number, true)] => Some(*number),
            _ => None,
        })
        .collect()
}

fn cost_label(value: Option<f64>) -> String {
    value.map_or_else(|| "Unreported".into(), |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use lente_kube::resources::{ServicePortSummary, ServiceSummary};

    use super::{Load, Period, Query, cost_label, tcp_ports, verified_uid};

    #[test]
    fn source_requires_the_verified_service_and_a_unique_tcp_port() {
        let mut service = ServiceSummary {
            name: "selected".into(),
            namespace: "team".into(),
            uid: Some("fixture-uid".into()),
            service_type: "ClusterIP".into(),
            cluster_ip: None,
            external_name: None,
            ports: [
                (9003, "TCP"),
                (8080, "TCP"),
                (8080, "UDP"),
                (53, "UDP"),
                (0, "TCP"),
            ]
            .map(|(port, protocol)| ServicePortSummary {
                port,
                protocol: protocol.into(),
                node_port: None,
            })
            .into(),
            ..Default::default()
        };
        let selection = service.clone();
        assert_eq!(
            verified_uid(&selection, &service, "team"),
            Some("fixture-uid")
        );
        assert_eq!(tcp_ports(&service), [9003]);
        assert_eq!(verified_uid(&selection, &service, "other"), None);
        service.uid = Some("replacement".into());
        assert_eq!(verified_uid(&selection, &service, "team"), None);
        service.uid.clone_from(&selection.uid);
        service.service_type = "ExternalName".into();
        assert_eq!(verified_uid(&selection, &service, "team"), None);
    }

    #[test]
    fn both_choices_are_required_and_windows_are_bounded_at_whole_seconds() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_123);
        for (period, seconds) in [
            (Period::Hour, 3600),
            (Period::Day, 86400),
            (Period::Week, 604800),
        ] {
            let window = period.window(now).unwrap();
            assert_eq!(window.end.as_second(), 1_800_000_000);
            assert_eq!(window.end.subsec_nanosecond(), 0);
            assert_eq!(window.end.as_second() - window.start.as_second(), seconds);
        }

        let mut query = Query::default();
        assert!(query.choices(query.revision).is_none());
        query.port = Some(9003);
        assert!(query.choices(query.revision).is_none());
        query.period = Some(Period::Hour);
        assert_eq!(
            query.choices(query.revision).map(|(port, _)| port),
            Some(9003)
        );
    }

    #[test]
    fn clearing_a_request_rejects_late_results_and_cost_labels_keep_zero() {
        let mut query = Query::default();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let window = Period::Hour.window(now).unwrap();
        query.load = Load::Loading(window);
        let old = query.revision;
        query.clear();
        query.load = Load::Loading(window);
        assert!(!query.complete(old, Err("stale fixture".into())));
        assert!(query.complete(query.revision, Ok(vec![])));
        assert!(matches!(query.load, Load::Ready(_, ref rows) if rows.is_empty()));
        query.clear();
        assert!(matches!(query.load, Load::Idle));
        assert_eq!(cost_label(None), "Unreported");
        assert_eq!(cost_label(Some(0.0)), "0");
        assert_eq!(cost_label(Some(1.25)), "1.25");
    }
}
