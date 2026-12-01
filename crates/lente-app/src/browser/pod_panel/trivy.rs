use gpui_kit::component::{
    ActiveTheme, StyledExt, alert::Alert, button::Button, scroll::Scrollbar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    generic_resources::GenericObjectSummary,
    pod_trivy::{PodReportLinks, ReportLink, ReportLinks},
    trivy_report::TrivyReportSummary,
};

use super::{
    super::{generic_browser::trivy as report_pane, scroll_table},
    Details, PodPanel, loading, run_on_tokio,
};

pub(super) const TRIVY_TAB: usize = super::VOLUMES_TAB + 1;

pub(super) struct TrivyView {
    links: Option<Result<PodReportLinks, String>>,
    selected: Option<SelectedReport>,
    request: Option<Task<()>>,
    revision: u64,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

struct SelectedReport {
    name: String,
    summary: Option<Result<TrivyReportSummary, String>>,
}

impl TrivyView {
    pub(super) fn new(cx: &mut Context<PodPanel>) -> Self {
        Self {
            links: None,
            selected: None,
            request: None,
            revision: 0,
            scroll: ScrollHandle::default(),
            focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.links = None;
        self.close_summary();
    }

    fn close_summary(&mut self) {
        self.selected = None;
        self.request = None;
        self.revision = self.revision.wrapping_add(1);
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub(super) fn render(&self, cx: &Context<PodPanel>) -> AnyElement {
        let revision = self.revision;
        let content = if let Some(SelectedReport { name, summary }) = &self.selected {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    Button::new("pod-back-to-trivy-reports")
                        .label("Back to security reports")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.trivy.revision == revision {
                                this.trivy.close_summary();
                                this.trivy.focus.focus(window, cx);
                                cx.notify();
                            }
                        })),
                )
                .child(div().font_semibold().child(name.clone()))
                .child(match summary {
                    None => loading("Loading Trivy report summary…"),
                    Some(Ok(summary)) => report_pane::render(summary),
                    Some(Err(error)) => Alert::error("pod-trivy-summary-error", error.clone())
                        .title("Could not load Trivy report summary")
                        .into_any_element(),
                })
                .into_any_element()
        } else {
            match &self.links {
                None => loading("Loading related Trivy reports…"),
                Some(Err(error)) => Alert::error("pod-trivy-links-error", error.clone())
                    .title("Could not load related Trivy reports")
                    .into_any_element(),
                Some(Ok(links)) => div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!(
                        "Direct report owner · {}/{}",
                        links.owner_kind, links.owner_name
                    ))
                    .child(self.link_list("Vulnerability Reports", &links.vulnerabilities, cx))
                    .child(self.link_list("Config Audit Reports", &links.config_audits, cx))
                    .into_any_element(),
            }
        };
        let theme = cx.theme();
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .id("pod-trivy-scroll")
                    .size_full()
                    .overflow_scroll()
                    .track_scroll(&self.scroll)
                    .track_focus(&self.focus)
                    .role(Role::Region)
                    .aria_label("Related Trivy reports")
                    .border_1()
                    .border_color(transparent_black())
                    .focus(|style| style.border_color(theme.ring))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        scroll_table(&this.trivy.scroll, &this.trivy.focus, event, window, cx);
                    }))
                    .child(content),
            )
            .child(Scrollbar::new(&self.scroll))
            .into_any_element()
    }

    fn link_list(&self, title: &'static str, state: &ReportLinks, cx: &Context<PodPanel>) -> Div {
        let revision = self.revision;
        let list = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().font_semibold().child(title));
        match state {
            ReportLinks::MissingApi => list.child("Report API is not served."),
            ReportLinks::Denied => list.child("Permission denied for report metadata."),
            ReportLinks::Incomplete => {
                list.child("Report metadata was incomplete. No links shown.")
            }
            ReportLinks::Unsupported => list.child("Metadata-only report links are unavailable."),
            ReportLinks::StaleDiscovery => list.child("Report API discovery is stale."),
            ReportLinks::Failed(error) => list.child(error.to_string()),
            ReportLinks::Ready(links) if links.is_empty() => {
                list.child("No directly owned reports found.")
            }
            ReportLinks::Ready(links) => list.children(links.iter().cloned().map(|link| {
                Button::new(SharedString::from(format!(
                    "pod-trivy-{}-{}",
                    link.resource.api.plural, link.object.name
                )))
                .label(link.object.name.clone())
                .accessibility_label(format!(
                    "Open {} {}",
                    link.resource.api.kind, link.object.name
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.trivy.revision == revision && this.tab == TRIVY_TAB {
                        this.open_trivy_link(&link, window, cx);
                    }
                }))
            })),
        }
    }
}

impl PodPanel {
    pub(super) fn load_trivy_links(&mut self, cx: &mut Context<Self>) {
        let Details::Ready { uid, .. } = &self.details else {
            return;
        };
        let pod = GenericObjectSummary {
            name: self.target.name.clone(),
            namespace: Some(self.access.namespace_name().into()),
            uid: Some(uid.clone()),
        };
        let access = self.access.clone();
        let revision = self.trivy.revision;
        let response = run_on_tokio(&self.runtime, async move {
            access.list_pod_report_links(&pod).await
        });
        self.trivy.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.trivy.revision == revision && this.tab == TRIVY_TAB {
                    this.trivy.links = Some(result);
                    cx.notify();
                }
            });
        }));
    }

    fn open_trivy_link(&mut self, link: &ReportLink, window: &mut Window, cx: &mut Context<Self>) {
        self.trivy.close_summary();
        let revision = self.trivy.revision;
        self.trivy.selected = Some(SelectedReport {
            name: link.object.name.clone(),
            summary: None,
        });
        self.trivy.focus.focus(window, cx);
        let (access, link) = (self.access.clone(), link.clone());
        let response = run_on_tokio(&self.runtime, async move {
            access
                .describe_trivy_report(&link.resource, &link.object)
                .await
        });
        self.trivy.request = Some(cx.spawn(async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.trivy.revision == revision
                    && this.tab == TRIVY_TAB
                    && let Some(selected) = &mut this.trivy.selected
                {
                    selected.summary = Some(result);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}
