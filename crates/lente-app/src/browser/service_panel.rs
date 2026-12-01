use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme, IconName, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    scroll::Scrollbar,
    tab::TabBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    resources::ServiceSummary,
    service_details::{EndpointSliceSummary, ServiceDetails, ServiceEndpoint},
};
use tokio::runtime::Handle;

use super::{
    loading, read_access::ReadAccess, resources::service_ports, run_on_tokio, scroll_table,
};

mod opencost;

pub(super) use opencost::tcp_ports;
use opencost::{OPENCOST_TAB, OpenCostView};

pub(super) fn same_service(left: &ServiceSummary, right: &ServiceSummary) -> bool {
    left.name == right.name
        && left.namespace == right.namespace
        && left
            .uid
            .as_deref()
            .is_some_and(|uid| !uid.is_empty() && right.uid.as_deref() == Some(uid))
}

enum DetailState {
    Loading,
    Failed(String),
    Ready {
        summary: Box<ServiceSummary>,
        yaml_raw: String,
        yaml_scroll: ScrollHandle,
        endpoints: EndpointView,
    },
}

enum EndpointView {
    Failed(String),
    Empty,
    Rows {
        rows: Arc<[EndpointRow]>,
        widest: Option<usize>,
    },
}

struct EndpointRow {
    text: String,
    heading: bool,
}

impl EndpointView {
    fn from_slices(slices: Vec<EndpointSliceSummary>, error: Option<String>) -> Self {
        if let Some(error) = error {
            return Self::Failed(error);
        }
        if slices.is_empty() {
            return Self::Empty;
        }
        let mut rows = Vec::new();
        for slice in slices {
            let ports = if slice.ports.is_empty() {
                "No ports reported".into()
            } else {
                slice
                    .ports
                    .iter()
                    .map(|port| {
                        let number = port
                            .port
                            .map_or_else(|| "Unspecified".into(), |number| number.to_string());
                        let protocol = port.protocol.as_deref().unwrap_or("TCP");
                        match port.name.as_deref().filter(|name| !name.is_empty()) {
                            Some(name) => format!("{name} {number}/{protocol}"),
                            None => format!("{number}/{protocol}"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            rows.push(EndpointRow {
                text: format!("{} · {} · {ports}", slice.name, slice.address_type),
                heading: true,
            });
            if slice.endpoints.is_empty() {
                rows.push(EndpointRow {
                    text: "No endpoints in this slice.".into(),
                    heading: false,
                });
            }
            rows.extend(slice.endpoints.iter().map(|endpoint| EndpointRow {
                text: endpoint_label(endpoint),
                heading: false,
            }));
        }
        let widest = rows
            .iter()
            .enumerate()
            .max_by_key(|(_, row)| row.text.chars().count())
            .map(|(index, _)| index);
        Self::Rows {
            rows: rows.into(),
            widest,
        }
    }
}

fn endpoint_label(endpoint: &ServiceEndpoint) -> String {
    let addresses = if endpoint.addresses.is_empty() {
        "No addresses".into()
    } else {
        endpoint.addresses.join(", ")
    };
    let conditions = &endpoint.conditions;
    let ready = match conditions.ready {
        Some(true) => "Ready",
        Some(false) => "Not ready",
        None => "Ready (default)",
    };
    let serving = match conditions.serving {
        Some(true) => " · Serving",
        Some(false) => " · Not serving",
        None => "",
    };
    let terminating = if conditions.terminating == Some(true) {
        " · Terminating"
    } else {
        ""
    };
    format!("{addresses} · {ready}{serving}{terminating}")
}

pub(super) struct ServicePanel {
    pub(super) selection: ServiceSummary,
    state: DetailState,
    tab: usize,
    endpoint_scroll: UniformListScrollHandle,
    endpoint_focus: FocusHandle,
    request: Option<Task<()>>,
    opencost: OpenCostView,
}

impl ServicePanel {
    pub(super) fn new(
        selection: ServiceSummary,
        access: ReadAccess,
        runtime: &Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = selection.clone();
        let opencost = OpenCostView::new(access.clone(), runtime.clone(), window, cx);
        let response = run_on_tokio(runtime, async move {
            let ServiceDetails {
                summary,
                yaml,
                endpoint_slices,
                endpoint_slices_error,
            } = access.describe_service(&selected).await?;
            let endpoints = EndpointView::from_slices(endpoint_slices, endpoint_slices_error);
            Ok((summary, yaml, endpoints))
        });
        let request = cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.state = match result {
                    Ok((summary, manifest, endpoints)) => {
                        this.opencost
                            .set_service(&this.selection, &summary, window, cx);
                        DetailState::Ready {
                            summary: Box::new(summary),
                            yaml_raw: manifest,
                            yaml_scroll: ScrollHandle::default(),
                            endpoints,
                        }
                    }
                    Err(error) => DetailState::Failed(error),
                };
                cx.notify();
            });
        });
        Self {
            selection,
            state: DetailState::Loading,
            tab: 0,
            endpoint_scroll: UniformListScrollHandle::new(),
            endpoint_focus: cx.focus_handle().tab_stop(true),
            request: Some(request),
            opencost,
        }
    }

    pub(super) fn cancel(&mut self) {
        self.request = None;
        self.state = DetailState::Loading;
        self.opencost.clear();
    }

    fn summary(
        &self,
        summary: &ServiceSummary,
        endpoints: &EndpointView,
        cx: &Context<Self>,
    ) -> AnyElement {
        let cluster_ip = match summary.cluster_ip.as_deref() {
            Some("None") => "Headless",
            Some(address) => address,
            None => "—",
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
                    .gap_3()
                    .child(format!("Type · {}", summary.service_type))
                    .child(format!("Cluster IP · {cluster_ip}"))
                    .when_some(summary.external_name.as_deref(), |fields, name| {
                        fields.child(format!("External name · {name}"))
                    })
                    .child(format!("Service ports · {}", service_ports(&summary.ports))),
            )
            .child(div().font_semibold().child("EndpointSlices"))
            .child(self.endpoints(endpoints, cx))
            .into_any_element()
    }

    fn endpoints(&self, view: &EndpointView, cx: &Context<Self>) -> AnyElement {
        let (rows, widest) = match view {
            EndpointView::Failed(error) => {
                return Alert::warning("service-endpoints-error", error.clone()).into_any_element();
            }
            EndpointView::Empty => {
                return Alert::info(
                    "service-endpoints-empty",
                    "No EndpointSlices for this Service.",
                )
                .into_any_element();
            }
            EndpointView::Rows { rows, widest } => (Arc::clone(rows), *widest),
        };
        let list = uniform_list("service-endpoint-rows", rows.len(), move |range, _, _| {
            range
                .map(|index| {
                    let row = &rows[index];
                    div()
                        .h(px(28.))
                        .px_2()
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .font_family("monospace")
                        .when(row.heading, |line| line.font_semibold())
                        .child(row.text.clone())
                })
                .collect()
        })
        .with_width_from_item(widest)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.endpoint_scroll)
        .size_full();
        let scroll = self.endpoint_scroll.0.borrow().base_handle.clone();
        let theme = cx.theme();
        div()
            .id("service-endpoints")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .role(Role::Region)
            .aria_label("Service EndpointSlices and endpoint readiness")
            .track_focus(&self.endpoint_focus)
            .border_1()
            .border_color(transparent_black())
            .focus(|style| style.border_color(theme.ring))
            .on_key_down(cx.listener(|this, event, window, cx| {
                let scroll = this.endpoint_scroll.0.borrow().base_handle.clone();
                scroll_table(&scroll, &this.endpoint_focus, event, window, cx);
            }))
            .child(list)
            .child(Scrollbar::new(&scroll))
            .into_any_element()
    }
}

impl Render for ServicePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.state {
            DetailState::Loading => return loading("Loading Service details…"),
            DetailState::Failed(error) => {
                return Alert::error("service-details-error", error.clone())
                    .title("Could not load Service details")
                    .into_any_element();
            }
            DetailState::Ready {
                summary, endpoints, ..
            } if self.tab == 0 => self.summary(summary, endpoints, cx),
            DetailState::Ready { summary, .. } if self.tab == OPENCOST_TAB => {
                self.opencost.render(&self.selection, summary, cx)
            }
            DetailState::Ready {
                yaml_raw,
                yaml_scroll,
                ..
            } => {
                let copy_yaml = yaml_raw.clone();
                let line_count = yaml_raw.lines().count();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(crate::ui::meta_chip(
                                format!("YAML · {line_count} lines · read-only"),
                                cx,
                            ))
                            .child(
                                Button::new("copy-service-yaml")
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .label("Copy YAML")
                                    .on_click(move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_yaml.clone(),
                                        ));
                                        crate::ui::toast_success(
                                            "YAML copied",
                                            "Copied Service manifest to clipboard.",
                                            window,
                                            cx,
                                        );
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            .child(crate::ui::yaml::render_yaml_viewer(
                                "service-yaml-viewer",
                                yaml_raw,
                                yaml_scroll,
                                cx,
                            ))
                            .child(Scrollbar::new(yaml_scroll)),
                    )
                    .into_any_element()
            }
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                TabBar::new("service-tabs")
                    .children(["Summary and endpoints", "YAML", "OpenCost"])
                    .selected_index(self.tab)
                    .on_click(cx.listener(|this, tab, _, cx| {
                        if this.tab == OPENCOST_TAB && *tab != OPENCOST_TAB {
                            this.opencost.clear();
                        }
                        this.tab = *tab;
                        cx.notify();
                    })),
            )
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EndpointSliceSummary, EndpointView, ServiceEndpoint, ServiceSummary, endpoint_label,
        same_service,
    };

    #[test]
    fn selection_requires_the_same_uid_name_and_namespace() {
        let original = ServiceSummary {
            name: "web".into(),
            namespace: "team".into(),
            uid: Some("original".into()),
            service_type: "ClusterIP".into(),
            cluster_ip: None,
            external_name: None,
            ports: vec![],
            ..Default::default()
        };
        assert!(same_service(&original, &original));
        let mut changed = original.clone();
        changed.uid = Some("recreated".into());
        assert!(!same_service(&original, &changed));
        changed = original.clone();
        changed.namespace = "other".into();
        assert!(!same_service(&original, &changed));
        changed = original.clone();
        changed.name = "other".into();
        assert!(!same_service(&original, &changed));
        changed.uid = None;
        assert!(!same_service(&changed, &changed));
    }

    #[test]
    fn endpoint_rows_distinguish_denied_empty_and_ready_states() {
        assert!(matches!(
            EndpointView::from_slices(vec![], None),
            EndpointView::Empty
        ));
        assert!(matches!(
            EndpointView::from_slices(vec![], Some("Permission denied".into())),
            EndpointView::Failed(message) if message == "Permission denied"
        ));
        let mut endpoint = ServiceEndpoint {
            addresses: vec!["10.0.0.2".into(), "10.0.0.3".into()],
            conditions: Default::default(),
        };
        assert_eq!(
            endpoint_label(&endpoint),
            "10.0.0.2, 10.0.0.3 · Ready (default)"
        );
        endpoint.conditions.ready = Some(false);
        endpoint.conditions.serving = Some(true);
        endpoint.conditions.terminating = Some(true);
        let mut slice = EndpointSliceSummary {
            name: "web-one".into(),
            namespace: "team".into(),
            address_type: "IPv4".into(),
            ports: vec![Default::default()],
            endpoints: vec![endpoint],
        };
        slice.ports[0].name = Some("http".into());
        slice.ports[0].port = Some(8080);
        let empty_slice = EndpointSliceSummary {
            name: "web-two".into(),
            ports: vec![],
            endpoints: vec![],
            ..slice.clone()
        };
        let EndpointView::Rows { rows, .. } =
            EndpointView::from_slices(vec![slice, empty_slice], None)
        else {
            panic!("expected EndpointSlice rows");
        };
        assert_eq!(rows[0].text, "web-one · IPv4 · http 8080/TCP");
        assert_eq!(
            rows[1].text,
            "10.0.0.2, 10.0.0.3 · Not ready · Serving · Terminating"
        );
        assert_eq!(rows[2].text, "web-two · IPv4 · No ports reported");
        assert_eq!(rows[3].text, "No endpoints in this slice.");
    }
}
